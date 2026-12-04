//! LLM 客户端：OpenAI 兼容协议（GLM / Ollama /v1 均适用）+ 按通道路由。

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 一轮对话消息。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    pub content: String,
    /// 模型返回的工具调用（assistant 消息可能携带）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Value>,
    /// 工具结果消息的调用 id（role=tool 时使用）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// 工具结果消息的名字（role=tool 时使用）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// OpenAI 兼容端点配置。
#[derive(Clone)]
pub struct Endpoint {
    /// 例: http://127.0.0.1:11434/v1 （Ollama）或 https://open.bigmodel.cn/api/paas/v4 （GLM）
    pub base_url: String,
    pub api_key: String,
    pub model: String,
}

/// 把 `Message` 列表变成线上 messages 数组（`frame` 决定最后一条 user 是否带图）。
///
/// 独立成函数而不是留在 `complete` 里：这是**形状**逻辑，能被单测钉死；
/// 而 `complete` 的另一半是网络，测不了。
fn wire_messages(messages: &[Message], frame: Option<&aether_ipc::FrameWire>) -> Vec<Value> {
    messages
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let mut v = serde_json::to_value(m).expect("Message 总能序列化");
            if let Some(f) = frame {
                if i + 1 == messages.len() && m.role == "user" {
                    // OpenAI 多模态形状：content 从字符串变成 part 数组。
                    // `data:` 前缀是必须的 —— 只给裸 base64，部分网关会当成 URL 去拉。
                    v["content"] = serde_json::json!([
                        { "type": "text", "text": m.content },
                        { "type": "image_url", "image_url": {
                            "url": format!("data:image/png;base64,{}", f.png_b64),
                        }},
                    ]);
                }
            }
            v
        })
        .collect()
}

/// 请求一次补全。tools 传 OpenAI tools 数组；返回 assistant 消息。
///
/// `en`：界面是否英文（§3.5）—— 这些错误会被显示成「AI 通道不可用: …」，
/// 所以**我们写的前缀**要跟着语言；url / HTTP 码 / 服务器正文是数据，保持原样。
///
/// `frame`：用户界面附带的屏幕快照（「AI 可见屏幕」）。只贴**最后一条 user 消息** ——
/// 工具轮次里最后一条是工具结果，重复附图既费 token，也会让模型把"上一轮看到的"
/// 当成新画面。
pub fn complete(
    endpoint: &Endpoint,
    messages: &[Message],
    tools: Option<&Value>,
    en: bool,
    frame: Option<&aether_ipc::FrameWire>,
) -> Result<Message> {
    let url = format!("{}/chat/completions", endpoint.base_url.trim_end_matches('/'));
    let msgs = wire_messages(messages, frame);
    let mut body = serde_json::json!({
        "model": endpoint.model,
        "messages": msgs,
        "temperature": 0.4,
    });
    if let Some(t) = tools {
        body["tools"] = t.clone();
    }

    // ureq 3：请求级配置走 `.config()..build()`；请求头方法 `.set(..)` 改名为
    // `.header(..)`；请求级超时用 `timeout_per_call`（v2 的 `.timeout(..)` 已移除）。
    //
    // 关键：非 2xx 时**必须把服务器正文带出来**。ureq 3 的 `Error::StatusCode`
    // 只携带状态码、不再附带响应体（v2 的 `Error::Status(code, r)` 已移除），
    // 因此这里在请求层关闭 `http_status_as_error`，拿到 `Ok(Response)` 后自行判状态码、
    // 自己读正文 —— 否则 Key 无效 / 模型名不存在 / 限流 / 网关 502 的真正原因
    // （写在正文里）会再次只剩一个状态码。
    let resp = match ureq::post(&url)
        .header("Authorization", &format!("Bearer {}", endpoint.api_key))
        .config()
        .http_status_as_error(false)
        .timeout_per_call(Some(std::time::Duration::from_secs(120)))
        .build()
        .send_json(body)
    {
        Ok(r) => r,
        Err(e) => {
            let what = if en { "LLM request failed" } else { "LLM 请求失败" };
            return Err(anyhow::Error::new(e).context(format!("{what}: {url}")));
        }
    };
    let code = resp.status().as_u16();
    let text = resp
        .into_body()
        .read_to_string()
        .with_context(|| {
            let what = if en {
                "reading the LLM response failed"
            } else {
                "读取 LLM 响应失败"
            };
            format!("{what}: {url}")
        })?;
    // 非 2xx：正文是唯一线索（Key 无效 / 模型名不存在 / 限流 / 网关 502），不能丢掉。
    if !(200..=299).contains(&code) {
        if en {
            anyhow::bail!(
                "LLM request failed: {url} → HTTP {code}; server said: {}",
                body_snippet(&text, en)
            );
        } else {
            anyhow::bail!(
                "LLM 请求失败: {url} → HTTP {code}；服务器返回: {}",
                body_snippet(&text, en)
            );
        }
    }
    let v: Value = serde_json::from_str(&text).with_context(|| {
        if en {
            format!(
                "LLM response is not JSON (a gateway may have intercepted it): {url}; body starts with: {}",
                body_snippet(&text, en)
            )
        } else {
            format!(
                "LLM 响应不是 JSON（可能被网关拦截）: {url}；正文开头: {}",
                body_snippet(&text, en)
            )
        }
    })?;

    let choice = v
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .cloned()
        .context(if en {
            "LLM response is missing choices[0].message"
        } else {
            "LLM 响应缺少 choices[0].message"
        })?;
    Ok(Message {
        role: "assistant".into(),
        content: choice
            .get("content")
            .and_then(|c| c.as_str())
            .unwrap_or("")
            .into(),
        tool_calls: choice.get("tool_calls").cloned(),
        tool_call_id: None,
        name: None,
    })
}

/// 本地 Ollama 探活（/v1/models）。
pub fn local_available(base_url: &str) -> bool {
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    ureq::get(&url)
        .config()
        .timeout_per_call(Some(std::time::Duration::from_secs(2)))
        .build()
        .call()
        .is_ok()
}

/// 把服务器正文压成一行并限长，供报错信息使用。
///
/// 折叠换行 + 限长：错误页可能是多行 HTML，长度不可控；
/// 按**字符**而非字节截断，中文不会切在半个字符上。
fn body_snippet(body: &str, en: bool) -> String {
    const MAX_CHARS: usize = 512;
    let one_line = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= MAX_CHARS {
        return one_line;
    }
    let head: String = one_line.chars().take(MAX_CHARS).collect();
    if en {
        format!("{head}… (body truncated)")
    } else {
        format!("{head}…（正文已截断）")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};

    /// 读完一个 HTTP 请求（请求头 + Content-Length 正文）。
    ///
    /// 不读完就关连接，Windows 会回 RST —— 客户端拿到的是"连接被重置"而不是
    /// 我们写好的响应，测试会偶发失败。所以这里老老实实排空。
    fn drain_request(sock: &mut TcpStream) {
        let mut req = Vec::new();
        let mut buf = [0u8; 1024];
        while !req.windows(4).any(|w| w == b"\r\n\r\n") {
            match sock.read(&mut buf) {
                Ok(0) | Err(_) => return,
                Ok(n) => req.extend_from_slice(&buf[..n]),
            }
        }
        let head_end = req
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|p| p + 4)
            .unwrap_or(req.len());
        let want: usize = String::from_utf8_lossy(&req[..head_end])
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                if k.eq_ignore_ascii_case("content-length") {
                    v.trim().parse().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        let mut remaining = want.saturating_sub(req.len().saturating_sub(head_end));
        while remaining > 0 {
            match sock.read(&mut buf) {
                Ok(0) | Err(_) => return,
                Ok(n) => remaining = remaining.saturating_sub(n),
            }
        }
    }

    /// 起一个只应答一次的本地假端点，返回它的 base_url（端口由系统分配）。
    fn spawn_stub(status_line: &'static str, body: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定本地端口");
        let addr = listener.local_addr().expect("取本地端口");
        std::thread::spawn(move || {
            if let Ok((mut sock, _)) = listener.accept() {
                drain_request(&mut sock);
                let resp = format!(
                    "{status_line}\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes());
                let _ = sock.flush();
            }
        });
        format!("http://{addr}/v1")
    }

    fn endpoint(base_url: String) -> Endpoint {
        Endpoint { base_url, api_key: "sk-test".into(), model: "test-model".into() }
    }

    fn user_msg(content: &str) -> Message {
        Message {
            role: "user".into(),
            content: content.into(),
            tool_calls: None,
            tool_call_id: None,
            name: None,
        }
    }

    /// 正常路径不能被这次改动破坏。
    #[test]
    fn successful_completion_parses_message() {
        let base = spawn_stub(
            "HTTP/1.1 200 OK",
            r#"{"choices":[{"message":{"role":"assistant","content":"排成两列了"}}]}"#,
        );
        let msg = complete(&endpoint(base), &[user_msg("排成两列")], None, false, None).expect("应成功");
        assert_eq!(msg.role, "assistant");
        assert_eq!(msg.content, "排成两列了");
        assert!(msg.tool_calls.is_none());
    }

    /// 真端点报错时，正文才是唯一线索 —— 不能只剩一个状态码。
    #[test]
    fn http_error_keeps_server_body() {
        let base = spawn_stub(
            "HTTP/1.1 401 Unauthorized",
            r#"{"error":{"message":"invalid api key"}}"#,
        );
        let err = complete(&endpoint(base), &[user_msg("hi")], None, false, None)
            .expect_err("401 应当报错");
        let msg = format!("{err:#}");
        assert!(msg.contains("401"), "应含状态码: {msg}");
        assert!(msg.contains("invalid api key"), "应带出服务器正文: {msg}");
    }

    /// 网关返回 HTML 错误页时，要能看出"不是 JSON"以及正文是什么。
    #[test]
    fn non_json_body_is_reported_with_snippet() {
        let base = spawn_stub(
            "HTTP/1.1 200 OK",
            "<html><body>502 Bad Gateway</body></html>",
        );
        let err = complete(&endpoint(base), &[user_msg("hi")], None, false, None)
            .expect_err("非 JSON 应当报错");
        let msg = format!("{err:#}");
        assert!(msg.contains("不是 JSON"), "应点明不是 JSON: {msg}");
        assert!(msg.contains("502 Bad Gateway"), "应带出正文片段: {msg}");
    }

    #[test]
    fn body_snippet_collapses_newlines_and_truncates() {
        assert_eq!(body_snippet("a\nb\r\n  c", false), "a b c");
        let long = "中".repeat(600);
        let cut = body_snippet(&long, false);
        assert!(cut.ends_with("…（正文已截断）"), "超长应截断: {cut}");
        // §3.5：这条后缀有英文版（en=true）
        assert!(body_snippet("abc", true).len() >= 3, "英文分支也要能跑");
        // 600 个中文字符按字节是 1800，若按字节截断会切出半个字符（变成 U+FFFD）
        assert!(!cut.contains('\u{FFFD}'), "截断必须落在字符边界上");
        assert_eq!(cut.chars().filter(|c| *c == '中').count(), 512);
    }

    #[test]
    fn body_snippet_keeps_short_body_intact() {
        assert_eq!(body_snippet("invalid api key", false), "invalid api key");
        assert_eq!(body_snippet("", false), "");
    }

    fn msg(role: &str, content: &str) -> Message {
        Message {
            role: role.into(),
            content: content.into(),
            tool_calls: None,
            tool_call_id: None,
            name: None,
        }
    }

    /// 没有快照时，content 必须是**字符串** —— 而不是"只有一段文本的数组"。
    /// 后者部分服务端也能吃，但会让"没开这个设置"的线上形状变样。
    #[test]
    fn wire_messages_keeps_plain_content_without_frame() {
        let msgs = vec![msg("system", "S"), msg("user", "你好")];
        let wire = wire_messages(&msgs, None);
        assert_eq!(wire.len(), 2);
        assert_eq!(wire[1]["content"], serde_json::json!("你好"));
    }

    /// 带快照时只有**最后一条 user** 变数组，且 `data:image/png;base64,` 前缀原样在
    /// （网关靠它判类型，剥掉就会当 URL 去拉）。
    #[test]
    fn wire_messages_attaches_frame_to_last_user_only() {
        let frame = aether_ipc::FrameWire {
            png_b64: "AAA=".into(),
            w: 10,
            h: 8,
        };
        let msgs = vec![
            msg("user", "第一句"),
            msg("assistant", ""),
            msg("user", "这个按钮在哪"),
        ];
        let wire = wire_messages(&msgs, Some(&frame));
        assert_eq!(wire[0]["content"], serde_json::json!("第一句"), "历史消息不该被改写");
        let parts = wire[2]["content"].as_array().expect("带图时应是数组");
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0]["type"], "text");
        assert_eq!(parts[0]["text"], "这个按钮在哪");
        assert_eq!(parts[1]["type"], "image_url");
        assert_eq!(parts[1]["image_url"]["url"], "data:image/png;base64,AAA=");
    }

    /// 最后一条是工具结果时不附图：工具轮次里重复外发同一张屏既费 token，
    /// 也会让模型把"上一轮看到的"当成新画面。
    #[test]
    fn wire_messages_skips_frame_when_last_is_tool() {
        let frame = aether_ipc::FrameWire {
            png_b64: "AAA=".into(),
            w: 10,
            h: 8,
        };
        let mut tool = msg("tool", "内容");
        tool.tool_call_id = Some("c1".into());
        tool.name = Some("read_file".into());
        let wire = wire_messages(&[msg("user", "读一下"), tool], Some(&frame));
        assert!(wire[0]["content"].is_string(), "历史 user 消息不该带图");
        assert!(wire[1]["content"].is_string(), "tool 消息不该被改成数组");
    }
}
