//! 钉钉 Stream 模式（长连接）客户端。
//!
//! 为什么用它：钉钉企业机器人「HTTP 回调」要求钉钉的中国服务器能公网入站访问我们的
//! 回调地址；hub 部署在海外(Vultr)时中国→海外常不可达，回调地址校验就失败。Stream 模式
//! 反过来——**hub 主动**用 AppKey/AppSecret 向钉钉网关建 WebSocket 长连接来收消息，不需要
//! 任何公网入站地址，绕开可达性问题。
//!
//! 流程：POST /v1.0/gateway/connections/open 拿 {endpoint,ticket} → 连 `endpoint?ticket=…`
//! → 收帧：SYSTEM/ping 回 pong、SYSTEM/disconnect 断开重连、机器人消息帧解析 text.content
//! → 复用 bot::dispatch 得回复 → 通过消息里的 sessionWebhook 回发 → 每帧回 ACK(code 200)。
//! 掉线由 supervise 退避重连；凭据变更由 run 管理器 abort 重启。

use std::collections::HashMap;
use std::time::Duration;

use anyhow::Context;
use tokio::time::timeout;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message;

use crate::state::SharedState;

// 对每个网络等待分别设限：只有外层重连循环、没有等待上限时，TCP 假活会永久困住它。
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// 空闲并不代表掉线；先发 WebSocket Ping 探活，再给对端一个有界的响应窗口。
/// 任一收到的帧都证明链路仍活着，Pong/业务帧继续交给原收帧循环处理。
async fn next_frame<S>(
    ws: &mut S,
    idle: Duration,
    probe: Duration,
) -> anyhow::Result<Option<Message>>
where
    S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
        + futures_util::Sink<Message, Error = tokio_tungstenite::tungstenite::Error>
        + Unpin,
{
    let msg = match timeout(idle, ws.next()).await {
        Ok(msg) => msg,
        Err(_) => {
            send_frame(ws, Message::Ping(b"agent-monitor-health".to_vec())).await?;
            timeout(probe, ws.next())
                .await
                .context("钉钉 Stream 探活超时，丢弃失效连接并重连")?
        }
    };
    msg.transpose().context("钉钉 Stream 读帧失败")
}

async fn send_frame<S>(ws: &mut S, msg: Message) -> anyhow::Result<()>
where
    S: futures_util::Sink<Message> + Unpin,
    S::Error: std::error::Error + Send + Sync + 'static,
{
    timeout(WRITE_TIMEOUT, ws.send(msg))
        .await
        .context("钉钉 Stream 写帧超时")??;
    Ok(())
}

/// 后台管理器：按 registry 里配置了 Stream 的钉钉应用，各维持一条长连接；凭据变更或
/// 配置删除时重启/停掉对应连接。
pub async fn run(state: SharedState) {
    // user -> (凭据签名, 监督任务句柄)
    let mut running: HashMap<String, (String, tokio::task::JoinHandle<()>)> = HashMap::new();
    loop {
        let desired: HashMap<String, (String, String)> = state
            .registry
            .read()
            .await
            .dingtalk_stream_apps()
            .into_iter()
            .map(|(u, k, s)| (u, (k, s)))
            .collect();

        // 停掉「已删除」或「凭据已变」的连接
        running.retain(|user, (sig, handle)| match desired.get(user) {
            Some((k, s)) if &format!("{k}\u{0}{s}") == sig && !handle.is_finished() => true,
            _ => {
                handle.abort();
                false
            }
        });

        // 启动缺失的连接
        for (user, (k, s)) in &desired {
            let sig = format!("{k}\u{0}{s}");
            if !running.contains_key(user) {
                let st = state.clone();
                let (user2, k2, s2) = (user.clone(), k.clone(), s.clone());
                let handle = tokio::spawn(async move { supervise(st, user2, k2, s2).await });
                running.insert(user.clone(), (sig, handle));
            }
        }

        // 平时 30s 扫一轮；用户刚改完机器人配置会立刻叫醒我们，免得他在钉钉那头
        // 等半分钟没反应、以为配错了。
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => {}
            _ = state.dingtalk_reload.notified() => {}
        }
    }
}

/// 单用户连接监督：断了就退避重连（3s→最长 60s）。
async fn supervise(state: SharedState, user: String, app_key: String, app_secret: String) {
    let mut backoff = 3u64;
    loop {
        match connect_once(&state, &user, &app_key, &app_secret).await {
            Ok(()) => {
                tracing::info!("钉钉 Stream 正常断开，准备重连 user={user}");
                backoff = 3;
            }
            Err(e) => {
                tracing::warn!("钉钉 Stream 连接异常 user={user}: {e}");
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(backoff)).await;
        backoff = (backoff * 2).min(60);
    }
}

/// 一条连接的完整生命周期：open → 连 ws → 收帧处理，直到断开或出错返回。
async fn connect_once(
    state: &SharedState,
    user: &str,
    app_key: &str,
    app_secret: &str,
) -> anyhow::Result<()> {
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(HTTP_TIMEOUT)
        .build()?;

    // 1) 拿网关连接端点 + ticket
    let open: Value = client
        .post("https://api.dingtalk.com/v1.0/gateway/connections/open")
        .json(&json!({
            "clientId": app_key,
            "clientSecret": app_secret,
            "subscriptions": [{ "type": "CALLBACK", "topic": "/v1.0/im/bot/messages/get" }],
            "ua": "agent-monitor-hub/1.0",
            "localIp": "127.0.0.1"
        }))
        .send()
        .await?
        .json()
        .await?;
    let endpoint = open
        .get("endpoint")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            anyhow::anyhow!("open 无 endpoint（AppKey/AppSecret 是否正确？）: {open}")
        })?;
    let ticket = open
        .get("ticket")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("open 无 ticket: {open}"))?;
    let url = format!("{endpoint}?ticket={}", crate::dingtalk::urlencode(ticket));

    // 2) 建 WebSocket
    let (mut ws, _) = timeout(CONNECT_TIMEOUT, tokio_tungstenite::connect_async(&url))
        .await
        .context("钉钉 Stream WebSocket 握手超时")??;
    tracing::info!("钉钉 Stream 已连接 user={user}");

    // 3) 收帧循环（读/回在同一流上顺序处理；耗时的回复另起任务，不挡 ping）
    while let Some(msg) = next_frame(&mut ws, IDLE_TIMEOUT, PROBE_TIMEOUT).await? {
        let text = match msg {
            Message::Text(t) => t,
            Message::Ping(p) => {
                send_frame(&mut ws, Message::Pong(p)).await?;
                continue;
            }
            Message::Close(_) => break,
            _ => continue,
        };
        let frame: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let ftype = frame.get("type").and_then(Value::as_str).unwrap_or("");
        let topic = frame
            .pointer("/headers/topic")
            .and_then(Value::as_str)
            .unwrap_or("");
        let message_id = frame
            .pointer("/headers/messageId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        match (ftype, topic) {
            // 心跳：回 pong（原样带回 data）
            ("SYSTEM", "ping") => {
                let data = frame.get("data").cloned().unwrap_or_else(|| json!("{}"));
                let pong = json!({
                    "specVersion": "1.0",
                    "type": "SYSTEM",
                    "headers": { "contentType": "application/json", "messageId": message_id, "topic": "pong" },
                    "data": data
                });
                send_frame(&mut ws, Message::Text(pong.to_string())).await?;
            }
            // 网关要求断开（会给新连接）：跳出去重连
            ("SYSTEM", "disconnect") => break,
            // 机器人消息
            (_, "/v1.0/im/bot/messages/get") => {
                // data 是一段 JSON 字符串
                let data_str = frame.get("data").and_then(Value::as_str).unwrap_or("{}");
                let m: Value = serde_json::from_str(data_str).unwrap_or(Value::Null);
                let msgtype = m.get("msgtype").and_then(Value::as_str).unwrap_or("");
                // 文字：text 直接取；richText（图文一起发）取其中的文字段
                let content = if msgtype == "richText" {
                    m.pointer("/content/richText")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|it| it.get("text").and_then(Value::as_str))
                                .collect::<Vec<_>>()
                                .join("")
                        })
                        .unwrap_or_default()
                        .trim()
                        .to_string()
                } else {
                    m.pointer("/text/content")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_string()
                };
                // 文件/图片：file(带 fileName) / picture / richText 内嵌多图 → 全部暂存待发
                let files = extract_files(&m, msgtype);
                let session_webhook = m
                    .get("sessionWebhook")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let webhook_expiry = m
                    .get("sessionWebhookExpiredTime")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                // 捕获发信人身份：主动推送（任务完成/需要操作）靠 OTO 发给这个人。
                // robotCode 缺省回落到 app_key（Stream 机器人一般二者一致）。
                let staff_id = m
                    .get("senderStaffId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let sender_nick = m
                    .get("senderNick")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let robot_code = m
                    .get("robotCode")
                    .or_else(|| m.get("chatbotUserId"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                // msgtype 与解析出的文件数都要记：少了它们，「文件没带上」在日志里完全是隐形的
                //（只看得到一条内容为空的消息，看不出它本来是个 pdf）。
                tracing::info!(
                    "钉钉 Stream 收到机器人消息 user={user} msgtype={msgtype} 文件数={} 内容={content:?} 有回发地址={}",
                    files.len(),
                    !session_webhook.is_empty()
                );
                // 明明是富媒体消息却一个下载码都没捞到 —— 这条消息的文件就此丢了。
                // 必须当场说出来：否则它会被当成一条空文本走完全程，人在目录里扑空还以为是
                // 落盘出了问题。带上 msgtype 是为了让这一句本身就够定位。
                //
                // 判据见 should_warn_unparsed_media：要**真的有非文字元素**却一个下载码都
                // 没解析出来才报。纯文字的 richText（粘贴带格式文本）不算。
                //
                // 在这里就把整句话拼好（而不是把 msgtype 带进下面的 spawn）：msgtype 借自 m，
                // 跨不过 spawn 的 'static 边界。
                let unparsed_media_warn = should_warn_unparsed_media(&m, msgtype, files.len())
                    .then(|| {
                        format!(
                            // 回执是 msgtype=text，markdown 不生效，`**…**` 会原样显示成星号
                            "⚠️ 收到一条 {msgtype} 消息，但没能从中取到文件下载码，\
                             这个文件没有被暂存。请把这句话连同文件类型告知维护者。"
                        )
                    });

                // 先 ACK 该帧（钉钉据此认为已消费）
                ack(&mut ws, &message_id).await?;

                // 「绑定 <码>」抢在认人之前：需要它的人正是还认不出来的那个。
                // 处理完直接回执，不进后面的文件暂存/dispatch。
                let bind_reply =
                    crate::bot::try_bind_command(state, &staff_id, &sender_nick, &content).await;

                // 认归属账号；未绑定 → 回引导（不落文件、不 dispatch）
                let account = match &bind_reply {
                    Some(_) => Err(String::new()), // 绑定指令：账号无关，下面按 bind_reply 回
                    None => {
                        crate::bot::resolve_account(
                            state,
                            user,
                            &staff_id,
                            &robot_code,
                            &sender_nick,
                        )
                        .await
                    }
                };

                // 带文件/图片：仅对已绑定账号暂存（按账号存，send_input 也按账号取）。
                // 多张图片/文件全部累积，落盘名去重避免互相覆盖（原来只取一张就是同名覆盖导致）。
                let has_files = !files.is_empty();
                if has_files {
                    if let Ok(acct) = &account {
                        let now = crate::state::now_secs();
                        let mut map = state.bot_pending_files.write().await;
                        let list = map.entry(acct.clone()).or_default();
                        for (code, name) in files {
                            let base = if name.trim().is_empty() {
                                format!("钉钉文件-{}", &code[..code.len().min(8)])
                            } else {
                                name
                            };
                            let fname = unique_name(list, &base);
                            list.push(crate::state::BotPendingFile {
                                download_code: code,
                                file_name: fname.clone(),
                                app_user: user.to_string(),
                                at: now,
                                bytes: None, // 钉钉延后下载，见 attach_pending_file
                            });
                            tracing::info!("钉钉 Stream 暂存待发文件 account={acct} name={fname}");
                        }
                    }
                }
                // 文件-only（没带文字指令）：回执提示，不进 dispatch
                let file_only = content.is_empty();

                // dispatch + 通过 sessionWebhook 回发，另起任务避免阻塞收帧（心跳要及时）
                if !session_webhook.is_empty() {
                    let ctx = crate::bot::ReplyCtx {
                        webhook: session_webhook.clone(),
                        expiry_ms: webhook_expiry,
                        staff_id,
                        robot_code,
                    };
                    // 入队必须在这里、在 spawn **之前**做，按消息到达的顺序。
                    //
                    // 攒批本身可以慢慢来（下面的 spawn 负责等窗口），但「第几个入队」不能交给
                    // 任务调度决定：spawn 的启动顺序与消息到达顺序无关，放进任务里就会出现
                    // 一批四条转发、第三条的任务起晚一步，1/2/4 先攒齐并下发、它才入队自成一批
                    // 的情况（线上抓到过）。这里只是拿锁 push 一下，不会挡住心跳。
                    // 纯文件那一条**也要进窗口**：它不占正文，但要把窗口往后推，好让
                    //「图片→文字→图片→文字」这样一次转发攒成同一批（见 bot::should_batch）。
                    let batch_gen = match &account {
                        Ok(acct)
                            if bind_reply.is_none()
                                && crate::bot::should_batch(has_files, &content) =>
                        {
                            Some(crate::bot::batch_push(state, acct, &content, &ctx).await)
                        }
                        _ => None,
                    };
                    let st = state.clone();
                    let cl = client.clone();
                    let sw = session_webhook.clone();
                    tokio::spawn(async move {
                        // None = 这条进了合并窗口、还在攒，本次不回执（见 bot::batch_flush）
                        let reply = match account {
                            // 绑定指令：直接回它的结果（此时 account 是占位的 Err）
                            _ if bind_reply.is_some() => bind_reply,
                            // 未绑定：回引导（登录链接 + 绑定码两条路）
                            Err(guide) => Some(guide),
                            Ok(acct) => match batch_gen {
                                // 已入合并窗口：等它到期，由最后一条负责合并下发与回执。
                                // 纯文件的那条也走这里 —— 窗口到期时若一句话都没攒到，
                                // batch_flush 只回「已收到文件」，不会下发空任务。
                                Some(g) => crate::bot::batch_flush(&st, &acct, g).await,
                                // 没入队且没正文：兜底回执（正常不会走到，条件已放行 file_only）
                                None if file_only => Some(crate::bot::FILE_ONLY_REPLY.to_string()),
                                // 没入队 = 指令，立即执行 —— 它的语义依赖单独成条，
                                // 攒起来会被并进正文。
                                None => Some(
                                    crate::bot::dispatch(&st, &acct, &content, Some(&ctx)).await,
                                ),
                            },
                        };
                        // 「没捞到下载码」的告警只**附加**，绝不顶替正常回执。
                        // 顶替过一次就会出事：带正文的富媒体已经在上面 batch_push 进了合并
                        // 窗口，若在这里直接返回告警，这条消息的 batch_flush 就永远不会被
                        // 调用 —— 整批攒着的正文谁也不负责下发，全丢。
                        // 攒批未到期（reply 为 None）时，告警先单独发一条，正文照旧由最后
                        // 一条负责。
                        let reply = match (unparsed_media_warn, reply) {
                            (Some(w), Some(r)) => Some(format!("{w}\n\n{r}")),
                            (Some(w), None) => Some(w),
                            (None, r) => r,
                        };
                        let Some(reply) = reply else {
                            return; // 窗口未到期，由这一批的最后一条负责回执
                        };
                        match cl
                            .post(&sw)
                            .json(&crate::bot::dingtalk_text_payload(&reply))
                            .send()
                            .await
                        {
                            Ok(resp) => {
                                let status = resp.status();
                                match resp.json::<Value>().await {
                                    Ok(body)
                                        if status.is_success()
                                            && body.get("errcode").and_then(Value::as_i64)
                                                == Some(0) =>
                                    {
                                        tracing::info!("钉钉 Stream 已回发 http={status}");
                                    }
                                    Ok(body) => tracing::warn!(
                                        "钉钉 Stream 回发被拒绝 http={status} errcode={:?}",
                                        body.get("errcode")
                                    ),
                                    Err(_) => tracing::warn!(
                                        "钉钉 Stream 回发响应无有效 JSON http={status}"
                                    ),
                                }
                            }
                            Err(e) => tracing::warn!("钉钉 Stream 回发失败: {e}"),
                        }
                    });
                } else {
                    tracing::warn!("钉钉 Stream 机器人消息无 sessionWebhook，无法回发");
                }
            }
            // 其它事件帧：也 ACK 掉，避免网关重投
            _ => {
                // 心跳(ping)已在上面单列，这里记录其它未知帧便于排查
                if ftype != "SYSTEM" {
                    tracing::info!("钉钉 Stream 收到未处理帧 type={ftype} topic={topic}");
                }
                if !message_id.is_empty() {
                    ack(&mut ws, &message_id).await?;
                }
            }
        }
    }
    Ok(())
}

/// 回一个 code=200 的 ACK 帧
async fn ack<S>(ws: &mut S, message_id: &str) -> anyhow::Result<()>
where
    S: SinkExt<Message> + Unpin,
    <S as futures_util::Sink<Message>>::Error: std::error::Error + Send + Sync + 'static,
{
    let ack = json!({
        "code": 200,
        "headers": { "contentType": "application/json", "messageId": message_id },
        "message": "OK",
        "data": "{}"
    });
    send_frame(ws, Message::Text(ack.to_string())).await?;
    Ok(())
}

/// 从机器人消息里抽取文件/图片的 (downloadCode, fileName)。支持 file / picture / richText 内嵌图片。
/// 无附件返回 (None, "")。
/// 从一条消息里抽出**全部**待发文件：(downloadCode, 建议文件名)。richText 内嵌多图会全取，
/// 不再只取第一张。名字可能重复（多张「图片.jpg」），去重交由存储时的 `unique_name`。
fn extract_files(m: &Value, msgtype: &str) -> Vec<(String, String)> {
    let by_path = match msgtype {
        "file" => m
            .pointer("/content/downloadCode")
            .and_then(Value::as_str)
            .map(|c| {
                let name = m
                    .pointer("/content/fileName")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                vec![(c.to_string(), name)]
            })
            .unwrap_or_default(),
        "picture" => m
            .pointer("/content/downloadCode")
            .or_else(|| m.pointer("/content/pictureDownloadCode"))
            .and_then(Value::as_str)
            .map(|c| vec![(c.to_string(), "图片.jpg".to_string())])
            .unwrap_or_default(),
        "richText" => m
            .pointer("/content/richText")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|it| it.get("downloadCode").and_then(Value::as_str))
                    .enumerate()
                    .map(|(i, c)| (c.to_string(), format!("图片{}.jpg", i + 1)))
                    .collect()
            })
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    if !by_path.is_empty() {
        return by_path;
    }
    // 写死的路径取不到就深捞一次。
    //
    // 下载码的字段名与层级并不只有上面这几种：不同来源（直接发、从聊天记录转发、钉盘选取）
    // 和钉钉自身的版本差异都会让它换地方。而取不到的后果是**静默**的 —— 这条消息会被当成
    // 一条没有文件的空文本走完全程，任务照常下发、回执还是「📤 已下发」的成功样子，
    // 人只能在目录里扑个空（线上就这么丢过 pdf）。宁可多捞一层，也好过悄悄丢掉。
    let name = m
        .pointer("/content/fileName")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(if msgtype == "picture" {
            "图片.jpg"
        } else {
            "钉钉文件"
        })
        .to_string();
    deep_download_codes(m.get("content").unwrap_or(&Value::Null))
        .into_iter()
        .enumerate()
        .map(|(i, c)| {
            (
                c,
                if i == 0 {
                    name.clone()
                } else {
                    format!("{i}-{name}")
                },
            )
        })
        .collect()
}

/// 该不该就「一个下载码都没捞到」当场告警。
///
/// 判据：**这条消息里确实有非文字的东西，却一个下载码都没解析出来**。
///
/// 这个判断写错过两次，两次的方向正好相反，所以两边都要钉住：
///
/// - 曾经多要求一个「content 为空」。而 richText（图文一起发）恰恰是最常见的形态，
///   「按这张图改一下」这种消息 content 非空，于是绕开告警、文件静默丢掉，回执还是成功样。
/// - 后来改成「非 text 且 0 文件」，又矫枉过正：用户从别处**粘一段带格式的纯文本**，
///   钉钉照样发 richText，数组里全是 `{"text": …}`、本来就一个文件都没有 —— 每条都要
///   挨一句「文件没被暂存」。告警一多就没人看，真丢文件那次也跟着被无视。
///
/// 所以 richText 要再看一眼数组里到底有没有非文字元素：钉钉的 richText 里文字是
/// `{"text": "…"}`、图片是 `{"downloadCode": "…", "type": "picture"}`，判据就是
/// **存在不含 `text` 键的元素**。数组本身取不到（结构和预期对不上）也报 —— 那种情况
/// 根本无从判断里面有没有文件，正是最该让人知道的。
///
/// 其余 msgtype（file / picture / 不认识的富媒体）msgtype 本身就宣告了有媒体，照报。
fn should_warn_unparsed_media(m: &Value, msgtype: &str, file_count: usize) -> bool {
    // 捞到了就别多嘴；msgtype 为空是坏帧（对每条坏帧刷屏没有意义）
    if file_count > 0 || msgtype.is_empty() || msgtype == "text" {
        return false;
    }
    if msgtype == "richText" {
        return match m.pointer("/content/richText").and_then(Value::as_array) {
            Some(arr) => arr.iter().any(|it| it.get("text").is_none()),
            None => true,
        };
    }
    true
}

/// 深捞 JSON 里所有「…downloadCode」字段（按出现顺序，去重）。
///
/// 只认字段名后缀，不认层级 —— 正是因为层级不可靠才要有这一步。
fn deep_download_codes(v: &Value) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::Object(map) => {
                for (k, val) in map {
                    if k.ends_with("ownloadCode") {
                        if let Some(s) = val.as_str().filter(|s| !s.trim().is_empty()) {
                            if !out.iter().any(|x| x == s) {
                                out.push(s.to_string());
                            }
                        }
                    }
                    walk(val, out);
                }
            }
            Value::Array(arr) => arr.iter().for_each(|it| walk(it, out)),
            _ => {}
        }
    }
    walk(v, &mut out);
    out
}

/// 文件名去重：已存在同名就在扩展名前加 -2/-3…，避免多张「图片.jpg」落盘时互相覆盖。
pub(crate) fn unique_name(existing: &[crate::state::BotPendingFile], name: &str) -> String {
    let taken = |n: &str| existing.iter().any(|f| f.file_name == n);
    if !taken(name) {
        return name.to_string();
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    let mut i = 2;
    loop {
        let cand = format!("{stem}-{i}{ext}");
        if !taken(&cand) {
            return cand;
        }
        i += 1;
    }
}

#[cfg(test)]
mod connection_tests {
    use super::*;
    use tokio::net::{TcpListener, TcpStream};
    use tokio_tungstenite::{accept_async, client_async};

    async fn pair() -> (
        tokio_tungstenite::WebSocketStream<TcpStream>,
        tokio_tungstenite::WebSocketStream<TcpStream>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            accept_async(tcp).await.unwrap()
        });
        let tcp = TcpStream::connect(addr).await.unwrap();
        let (client, _) = client_async("ws://localhost/", tcp).await.unwrap();
        (client, server.await.unwrap())
    }

    // TCP 保持打开但服务端不再读写：必须退出，交回 supervise 重连。
    #[tokio::test]
    async fn silent_open_socket_times_out() {
        let (mut client, _silent_server) = pair().await;
        let result = timeout(
            Duration::from_secs(2),
            next_frame(
                &mut client,
                Duration::from_millis(20),
                Duration::from_millis(100),
            ),
        )
        .await
        .expect("假活连接不能无限等");
        assert!(result.unwrap_err().to_string().contains("探活超时"));
    }

    // 没有业务消息时，健康连接仍能以 Pong 通过探活。
    #[tokio::test]
    async fn idle_healthy_socket_answers_probe() {
        let (mut client, mut server) = pair().await;
        let responder = tokio::spawn(async move {
            assert!(matches!(
                server.next().await.unwrap().unwrap(),
                Message::Ping(_)
            ));
            server.flush().await.unwrap(); // tungstenite 自动排入 Pong
            server
        });
        let msg = timeout(
            Duration::from_secs(2),
            next_frame(
                &mut client,
                Duration::from_millis(20),
                Duration::from_secs(1),
            ),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        assert!(matches!(msg, Message::Pong(_)));
        let _server = responder.await.unwrap();
    }

    // 探活期间到达的指令也必须交给业务循环，不能被 watchdog 吞掉。
    #[tokio::test]
    async fn message_during_probe_is_preserved() {
        let (mut client, mut server) = pair().await;
        let responder = tokio::spawn(async move {
            assert!(matches!(
                server.next().await.unwrap().unwrap(),
                Message::Ping(_)
            ));
            // 先把自动 Pong 清掉，下一帧发真正的指令。
            server.flush().await.unwrap();
            server.send(Message::Text("会话".into())).await.unwrap();
            server
        });
        let first = next_frame(
            &mut client,
            Duration::from_millis(20),
            Duration::from_secs(1),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(matches!(first, Message::Pong(_)));
        let msg = next_frame(&mut client, Duration::from_secs(1), Duration::from_secs(1))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(msg, Message::Text("会话".into()));
        let _server = responder.await.unwrap();
    }

    #[tokio::test]
    async fn peer_close_returns_without_waiting_for_probe() {
        let (mut client, mut server) = pair().await;
        server.close(None).await.unwrap();
        let msg = timeout(
            Duration::from_secs(1),
            next_frame(
                &mut client,
                Duration::from_secs(60),
                Duration::from_secs(30),
            ),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        assert!(matches!(msg, Message::Close(_)));
    }
}

#[cfg(test)]
mod extract_files_tests {
    use super::extract_files;
    use serde_json::json;

    /// 标准结构照旧 —— 兜底不能改变原本就能解析的情形。
    #[test]
    fn standard_shapes_unchanged() {
        let m = json!({"content": {"downloadCode": "c1", "fileName": "a.pdf"}});
        assert_eq!(
            extract_files(&m, "file"),
            vec![("c1".into(), "a.pdf".into())]
        );

        let m = json!({"content": {"pictureDownloadCode": "p1"}});
        assert_eq!(
            extract_files(&m, "picture"),
            vec![("p1".into(), "图片.jpg".into())]
        );

        let m = json!({"content": {"richText": [
            {"downloadCode": "r1"}, {"text": "说明"}, {"downloadCode": "r2"}]}});
        assert_eq!(
            extract_files(&m, "richText"),
            vec![
                ("r1".into(), "图片1.jpg".into()),
                ("r2".into(), "图片2.jpg".into())
            ]
        );
    }

    /// 下载码换了层级/字段名也要捞得到。
    ///
    /// 取不到的后果是**静默**的：消息被当成一条没有文件的空文本走完全程，任务照常下发、
    /// 回执还是「📤 已下发」的成功样子，人只能在目录里扑空（线上就这么丢过 pdf）。
    #[test]
    fn nested_or_renamed_code_still_found() {
        // 嵌在附件数组里
        let m = json!({"content": {"attachments": [{"fileDownloadCode": "x9", "fileName": "报告.pdf"}]},
                       "msgtype": "file"});
        assert_eq!(
            extract_files(&m, "file"),
            vec![("x9".into(), "钉钉文件".into())]
        );

        // fileName 在 content 顶层、下载码在深处
        let m = json!({"content": {"fileName": "年报.pdf", "space": {"downloadCode": "d7"}}});
        assert_eq!(
            extract_files(&m, "file"),
            vec![("d7".into(), "年报.pdf".into())]
        );

        // 完全不认识的 msgtype，只要有下载码也捞出来
        let m = json!({"content": {"someDownloadCode": "k1"}});
        assert_eq!(
            extract_files(&m, "spaceFile"),
            vec![("k1".into(), "钉钉文件".into())]
        );
    }

    /// 多个下载码要全部捞到且去重，文件名不能互相覆盖。
    #[test]
    fn multiple_codes_deduped_and_named_apart() {
        let m = json!({"content": {"a": {"downloadCode": "c1"}, "b": {"downloadCode": "c2"},
                                   "dup": {"downloadCode": "c1"}}});
        let got = extract_files(&m, "file");
        assert_eq!(got.len(), 2, "重复的下载码要去掉：{got:?}");
        assert_ne!(got[0].1, got[1].1, "两个文件不能同名，否则落盘互相覆盖");
    }

    /// 真的没有文件就别硬造 —— 纯文本消息不该被当成富媒体。
    #[test]
    fn plain_text_yields_nothing() {
        let m = json!({"text": {"content": "#7 跑一下"}});
        assert!(extract_files(&m, "text").is_empty());
    }

    /// 富媒体没捞到码就必须告警 —— **带不带正文都一样**。
    ///
    /// 曾经的判据多要求一个「content 为空」，于是「图片 + 一句话」（richText，最常见的
    /// 形态）解析失败时不告警，文件静默丢掉、回执还是成功样。
    #[test]
    fn warns_on_media_without_code_even_with_text() {
        use super::should_warn_unparsed_media;
        // 图 + 一句话：数组里那个图片元素没有 text 键，下载码却没解出来 → 必须告警
        let with_text = json!({"content": {"richText": [
            {"text": "按这张图改一下"}, {"type": "picture"}]}});
        assert!(
            should_warn_unparsed_media(&with_text, "richText", 0),
            "图文一起发也要告警"
        );
        // richText 结构完全对不上预期 —— 里面有没有文件根本无从判断，正是最该报的
        let broken = json!({"content": {"foo": "bar"}});
        assert!(
            should_warn_unparsed_media(&broken, "richText", 0),
            "结构对不上就该报"
        );

        let file = json!({"content": {"fileName": "a.pdf"}});
        assert!(should_warn_unparsed_media(&file, "file", 0));
        assert!(
            should_warn_unparsed_media(&file, "spaceFile", 0),
            "不认识的富媒体类型也要告警"
        );
        // 解析出来了就别多嘴
        assert!(!should_warn_unparsed_media(&with_text, "richText", 1));
        assert!(!should_warn_unparsed_media(&file, "file", 2));
        // 纯文本与解析不出 msgtype 的坏帧不告警（后者会变成对每条坏帧刷屏）
        assert!(!should_warn_unparsed_media(&json!({}), "text", 0));
        assert!(!should_warn_unparsed_media(&json!({}), "", 0));
    }

    /// 纯文字的 richText 不许告警。
    ///
    /// 用户从别处粘一段**带格式的纯文本**，钉钉发的就是 richText，数组里全是
    /// `{"text": …}`、本来就一个文件都没有。按「非 text 且 0 文件」判，这种消息每条都要
    /// 挨一句「文件没被暂存」—— 告警一多就没人看了，真丢文件那次也跟着被无视。
    #[test]
    fn plain_rich_text_does_not_warn() {
        use super::should_warn_unparsed_media;
        let pasted = json!({"content": {"richText": [
            {"text": "第一段", "bold": true}, {"text": "第二段"}]}});
        assert!(
            !should_warn_unparsed_media(&pasted, "richText", 0),
            "粘贴的带格式纯文本不该告警"
        );
        // 空数组同理：里面什么都没有，没有「丢了文件」这回事
        let empty = json!({"content": {"richText": []}});
        assert!(!should_warn_unparsed_media(&empty, "richText", 0));
        // 而这些确实没有文件，extract_files 也确实捞不到东西 —— 两边判据不能打架
        assert!(extract_files(&pasted, "richText").is_empty());
        assert!(extract_files(&empty, "richText").is_empty());
    }
}
