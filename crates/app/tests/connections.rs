#[allow(dead_code)]
#[path = "../src/connections.rs"]
mod connections;
#[allow(dead_code)]
#[path = "../src/diagnostics.rs"]
mod diagnostics;
#[allow(dead_code)]
#[path = "../src/switch.rs"]
mod switch;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio::time::{timeout, Duration};

const LOCAL_DELAY_URL: &str = "http://127.0.0.1/generate_204";
const GET_LOCAL_PROXY_DELAY: &str =
    "GET /proxies/node/delay?url=http%3A%2F%2F127.0.0.1%2Fgenerate_204&timeout=2000 HTTP/1.1";

fn assert_controller_calls(requests: &[String], expected: &[&str], switched_to: &[&str]) {
    assert_eq!(
        requests
            .iter()
            .map(|request| request.lines().next().unwrap())
            .collect::<Vec<_>>(),
        expected,
        "控制器请求的数量、顺序及端点必须完全匹配"
    );
    let mut put_bodies = Vec::new();
    for request in requests {
        let (header, body) = request.split_once("\r\n\r\n").unwrap();
        let mut parts = header.lines().next().unwrap().split_whitespace();
        let method = parts.next().unwrap();
        let path = parts.next().unwrap();
        // 只验证 HTTP 调用无配置重载/重启端点，不据此声称进程 PID 未变化。
        assert!(!path.starts_with("/configs"), "不应重载配置: {request}");
        assert!(!path.starts_with("/restart"), "不应请求重启: {request}");
        assert!(header.contains("\r\nHost: 127.0.0.1\r\n"));
        assert!(header.contains("\r\nAuthorization: Bearer test-secret\r\n"));
        if method == "PUT" {
            assert_eq!(path, "/proxies/PROXY");
            assert!(header.contains("Content-Type: application/json\r\n"));
            assert!(header.contains(&format!("Content-Length: {}\r\n", body.len())));
            let value = serde_json::from_str::<serde_json::Value>(body).unwrap();
            assert!(
                !value["name"]
                    .as_str()
                    .unwrap()
                    .eq_ignore_ascii_case("DIRECT"),
                "不能切换或回退到 DIRECT"
            );
            put_bodies.push(value);
        } else {
            assert_eq!(method, "GET");
            assert!(body.is_empty());
        }
    }
    assert_eq!(
        put_bodies,
        switched_to
            .iter()
            .map(|name| serde_json::json!({ "name": name }))
            .collect::<Vec<_>>(),
        "PUT 必须只切换到预期节点（或恢复旧出口）"
    );
}

fn response(status: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

// 每次请求建立独立的本地 TCP 连接，不访问外网；完整读取请求体再响应。
async fn fake_controller(responses: Vec<String>) -> (u16, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        timeout(Duration::from_secs(5), async move {
            let mut requests = Vec::new();
            for response in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                loop {
                    let mut chunk = [0u8; 1024];
                    let n = stream.read(&mut chunk).await.unwrap();
                    assert_ne!(n, 0, "请求意外截断");
                    request.extend_from_slice(&chunk[..n]);
                    assert!(request.len() <= 64 * 1024, "测试请求过大");
                    if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        let header = std::str::from_utf8(&request[..end]).unwrap();
                        let content_len = header
                            .lines()
                            .filter_map(|line| line.split_once(':'))
                            .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                            .map(|(_, value)| value.trim().parse::<usize>().unwrap())
                            .unwrap_or(0);
                        if request.len() >= end + 4 + content_len {
                            assert_eq!(request.len(), end + 4 + content_len);
                            break;
                        }
                    }
                }
                requests.push(String::from_utf8(request).unwrap());
                stream.write_all(response.as_bytes()).await.unwrap();
                stream.shutdown().await.unwrap();
            }
            // 保留短暂接收窗口，避免最后一次响应后关闭监听而漏掉意外请求；
            // 空脚本也能断言拒绝操作时没有任何 HTTP 调用。
            assert!(
                timeout(Duration::from_millis(100), listener.accept())
                    .await
                    .is_err(),
                "出现脚本之外的控制器请求"
            );
            requests
        })
        .await
        .expect("本地假控制器超时")
    });
    (port, task)
}

#[tokio::test]
async fn switch_accepts_2xx_including_no_content() {
    for status in [200, 201, 202, 204, 206, 299] {
        let (port, server) = fake_controller(vec![response(&format!("{status} OK"), "")]).await;
        connections::switch_proxy("node", port, "test-secret")
            .await
            .unwrap();
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].starts_with("PUT /proxies/PROXY HTTP/1.1\r\n"));
        assert!(requests[0].contains("\r\nAuthorization: Bearer test-secret\r\n"));
    }

    let (port, server) = fake_controller(vec![
        "HTTP/1.0 204 No Content\r\nContent-Length: 0\r\n\r\n".to_string(),
    ])
    .await;
    connections::switch_proxy("node", port, "").await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn switch_rejects_non_2xx_and_malformed_status() {
    for status in [
        "199 Informational",
        "300 Redirect",
        "302 Found",
        "400 Bad Request",
        "401 Unauthorized",
        "404 Not Found",
        "409 Conflict",
        "500 Internal Server Error",
        "599 Error",
    ] {
        let (port, server) = fake_controller(vec![response(status, "")]).await;
        let error = connections::switch_proxy("node", port, "test-secret")
            .await
            .unwrap_err();
        assert!(error.contains(status), "{error}");
        server.await.unwrap();
    }
    for raw in [
        "HTTP/1.1 2000 Invalid\r\n\r\n",
        "HTTP/1.1 +200 Invalid\r\n\r\n",
        "HTTP/1.1 2x0 Invalid\r\n\r\n",
        "INVALID 204 No Content\r\n\r\n",
        "HTTP/1.1 204 No Content\r\n",
    ] {
        let (port, server) = fake_controller(vec![raw.to_string()]).await;
        assert!(connections::switch_proxy("node", port, "").await.is_err());
        server.await.unwrap();
    }
}

#[tokio::test]
async fn switch_serializes_node_name_and_utf8_content_length() {
    let name = "香港 \"节点\"\\线路\n\t #2";
    let (port, server) = fake_controller(vec![response("204 No Content", "")]).await;
    connections::switch_proxy(name, port, "test-secret")
        .await
        .unwrap();
    let requests = server.await.unwrap();
    let (header, body) = requests[0].split_once("\r\n\r\n").unwrap();
    assert!(header.contains("Content-Type: application/json"));
    assert!(header.contains(&format!("Content-Length: {}", body.len())));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(body).unwrap(),
        serde_json::json!({ "name": name })
    );
}

#[tokio::test]
async fn proxy_group_preserves_actual_member_names_and_proxy_now_reuses_it() {
    let now = "香港 \"节点\"\\线路 #2";
    let all = vec![
        "DIRECT".to_string(),
        "香港节点".to_string(),
        now.to_string(),
    ];
    let body = serde_json::json!({
        "now": now,
        "all": all,
        "type": "Selector",
        "history": []
    })
    .to_string();
    let (port, server) = fake_controller(vec![response("200 OK", &body); 2]).await;
    let group = connections::proxy_group(port, "test-secret").await.unwrap();
    assert_eq!(group.now, now);
    assert_eq!(group.all, all);
    assert_eq!(
        connections::proxy_now(port, "test-secret").await.unwrap(),
        now
    );
    for request in server.await.unwrap() {
        assert!(request.starts_with("GET /proxies/PROXY HTTP/1.1\r\n"));
        assert!(request.contains("\r\nAuthorization: Bearer test-secret\r\n"));
    }
}

#[tokio::test]
async fn proxy_group_rejects_empty_or_invalid_body_even_on_2xx() {
    for body in [
        "",
        "not json",
        "null",
        r#"{"now":"node"}"#,
        r#"{"all":["node"]}"#,
        r#"{"now":42,"all":["node"]}"#,
        r#"{"now":"node","all":"node"}"#,
        r#"{"now":"node","all":[42]}"#,
    ] {
        let (port, server) = fake_controller(vec![response("200 OK", body)]).await;
        assert!(connections::proxy_group(port, "").await.is_err(), "{body}");
        server.await.unwrap();
    }
    let (port, server) = fake_controller(vec![response("204 No Content", "")]).await;
    assert!(connections::proxy_now(port, "").await.is_err());
    server.await.unwrap();
}

#[tokio::test]
async fn confirmed_switch_requires_matching_get_after_put() {
    let name = "香港 \"节点\"\\线路 #2";
    let body = serde_json::json!({ "now": name, "all": [name] }).to_string();
    let (port, server) = fake_controller(vec![
        response("204 No Content", ""),
        response("200 OK", &body),
    ])
    .await;
    connections::switch_proxy_confirmed(name, port, "test-secret")
        .await
        .unwrap();
    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].starts_with("PUT /proxies/PROXY "));
    assert!(requests[1].starts_with("GET /proxies/PROXY "));
}

#[tokio::test]
async fn confirmed_switch_fails_on_mismatch_or_failed_confirmation() {
    for get_response in [
        response("200 OK", r#"{"now":"old-node","all":["old-node","node"]}"#),
        response("200 OK", r#"{"now":"DIRECT","all":["DIRECT","node"]}"#),
        response("503 Unavailable", ""),
        response("204 No Content", ""),
    ] {
        let (port, server) =
            fake_controller(vec![response("204 No Content", ""), get_response]).await;
        assert!(connections::switch_proxy_confirmed("node", port, "")
            .await
            .is_err());
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].starts_with("GET /proxies/PROXY "));
    }
    let (port, server) = fake_controller(vec![response("400 Bad Request", "")]).await;
    assert!(connections::switch_proxy_confirmed("node", port, "")
        .await
        .is_err());
    assert_eq!(server.await.unwrap().len(), 1);
}

#[tokio::test]
async fn proxy_delay_classifies_node_and_controller_failures() {
    for status in ["503 Service Unavailable", "504 Gateway Timeout"] {
        let (port, server) = fake_controller(vec![response(
            status,
            r#"{"error":"context deadline exceeded"}"#,
        )])
        .await;
        let error = connections::proxy_delay("node", LOCAL_DELAY_URL, 2000, port, "")
            .await
            .unwrap_err();
        assert!(error.starts_with("node_unreachable:"), "{error}");
        assert!(error.contains("context deadline exceeded"), "{error}");
        server.await.unwrap();
    }
    let (port, server) = fake_controller(vec![response("401 Unauthorized", "bad secret")]).await;
    let error = connections::proxy_delay("node", LOCAL_DELAY_URL, 2000, port, "")
        .await
        .unwrap_err();
    assert!(error.starts_with("controller_rejected:"), "{error}");
    server.await.unwrap();
}

#[tokio::test]
async fn proxy_delay_accepts_u32_max_but_rejects_overflow() {
    for delay in [
        u64::from(u32::MAX),
        u64::from(u32::MAX) + 1,
        u64::from(u32::MAX) + 2,
        u64::MAX,
    ] {
        let body = serde_json::json!({ "delay": delay }).to_string();
        let (port, server) = fake_controller(vec![response("200 OK", &body)]).await;
        let result =
            connections::proxy_delay("node", LOCAL_DELAY_URL, 2000, port, "test-secret").await;
        if delay == u64::from(u32::MAX) {
            assert_eq!(result, Ok(u32::MAX));
        } else {
            let error = result.unwrap_err();
            assert!(error.starts_with("invalid_response:"), "{error}");
        }
        assert_controller_calls(&server.await.unwrap(), &[GET_LOCAL_PROXY_DELAY], &[]);
    }
}

#[tokio::test]
async fn proxy_delay_preserves_url_encoding_and_validates_body() {
    let (port, server) = fake_controller(vec![response("200 OK", r#"{"delay":42}"#)]).await;
    assert_eq!(
        connections::proxy_delay(
            "a/b \"\\",
            "https://example.invalid/a?x=1&y=2",
            1000,
            port,
            ""
        )
        .await
        .unwrap(),
        42
    );
    let requests = server.await.unwrap();
    assert!(requests[0].starts_with(
        "GET /proxies/a%2Fb%20%22%5C/delay?url=https%3A%2F%2Fexample.invalid%2Fa%3Fx%3D1%26y%3D2&timeout=1000 HTTP/1.1\r\n"
    ));
    let (port, server) = fake_controller(vec![response("204 No Content", "")]).await;
    let error = connections::proxy_delay("node", "https://example.invalid", 1000, port, "")
        .await
        .unwrap_err();
    assert!(error.starts_with("invalid_response:"), "{error}");
    server.await.unwrap();
}
