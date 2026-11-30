//! Sending the prepared request upstream over the pooled reqwest client or
//! the header-case-preserving hyper path.

use super::*;

impl RequestForwarder {
    /// Send one prepared request. Streaming requests bound only the wait for
    /// response headers (first-byte timeout); the body is left to the stream
    /// processor's idle timeout.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn send_upstream(
        &self,
        url: &str,
        target_for_log: &str,
        method: &http::Method,
        headers: http::HeaderMap,
        extensions: &Extensions,
        body_bytes: Vec<u8>,
        request_is_streaming: bool,
        preserve_exact_header_case: bool,
        is_copilot: bool,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<ProxyResponse, ProxyError> {
        // 确定超时
        let timeout = if self.non_streaming_timeout.is_zero() {
            std::time::Duration::from_secs(600) // 默认 600 秒
        } else {
            self.non_streaming_timeout
        };
        let started = tokio::time::Instant::now();
        if deadline.is_some_and(|at| at <= started) {
            return Err(ProxyError::Timeout(
                "Copilot Auto request deadline elapsed".into(),
            ));
        }
        // 两条传输路径都使用首包超时等待响应头，并受 Copilot Auto 总截止时间约束。
        let effective_deadline = if request_is_streaming {
            let configured = if self.streaming_first_byte_timeout.is_zero() {
                timeout
            } else {
                self.streaming_first_byte_timeout
            };
            let header_deadline = started + configured;
            Some(
                deadline
                    .map(|at| at.min(header_deadline))
                    .unwrap_or(header_deadline),
            )
        } else {
            deadline
        };

        let send_timeout = effective_deadline
            .map(|at| at.saturating_duration_since(started))
            .unwrap_or(timeout);

        // 获取全局代理 URL（上游是本机地址时直连，不送进代理）
        let (upstream_proxy_url, client) = crate::proxy::http_client::upstream_for_url(url);

        // SOCKS5 代理不支持 CONNECT 隧道，需要用 reqwest
        let is_socks_proxy = upstream_proxy_url
            .as_deref()
            .map(|u| u.starts_with("socks5"))
            .unwrap_or(false);

        // 发送请求
        Ok(if is_socks_proxy || !preserve_exact_header_case {
            // OpenAI / Copilot / Codex 类后端不依赖原始 header 大小写；走 reqwest
            // 连接池，避免 raw TCP/TLS path 每次请求都重新握手。SOCKS5 也只能走 reqwest。
            log::debug!(
                "[Forwarder] Using pooled reqwest client (preserve_exact_header_case={preserve_exact_header_case}, socks_proxy={is_socks_proxy})"
            );
            let request_body = Bytes::from(body_bytes);
            let mut transport_attempt = 1usize;
            let reqwest_resp = loop {
                let now = tokio::time::Instant::now();
                if effective_deadline.is_some_and(|at| at <= now) {
                    return Err(ProxyError::Timeout(
                        "Upstream response header deadline elapsed".into(),
                    ));
                }
                let mut request = client.request(method.clone(), url);
                if request_is_streaming {
                    request = request.timeout(std::time::Duration::from_secs(24 * 60 * 60));
                } else if deadline.is_some() || !self.non_streaming_timeout.is_zero() {
                    request = request.timeout(
                        effective_deadline
                            .map(|at| at.saturating_duration_since(now))
                            .unwrap_or(timeout),
                    );
                }
                for (key, value) in &headers {
                    request = request.header(key, value);
                }
                let send = request.body(request_body.clone()).send();
                let send_result = if let Some(at) = effective_deadline {
                    tokio::time::timeout_at(at, send).await.map_err(|_| {
                        ProxyError::Timeout("Upstream response header deadline elapsed".into())
                    })?
                } else {
                    send.await
                };
                match send_result {
                    Ok(response) => break response,
                    Err(error)
                        if should_retry_copilot_connect_error(
                            is_copilot,
                            error.is_connect(),
                            transport_attempt,
                            self.max_attempts,
                        ) =>
                    {
                        let delay = copilot_connect_retry_delay(transport_attempt);
                        log::warn!(
                            "[Copilot] Upstream connection attempt {transport_attempt}/{} failed: {}; retrying in {}ms",
                            self.max_attempts,
                            error.without_url(),
                            delay.as_millis()
                        );
                        if let Some(at) = effective_deadline {
                            tokio::time::timeout_at(at, tokio::time::sleep(delay))
                                .await
                                .map_err(|_| {
                                    ProxyError::Timeout(
                                        "Upstream response header deadline elapsed".into(),
                                    )
                                })?;
                        } else {
                            tokio::time::sleep(delay).await;
                        }
                        transport_attempt += 1;
                    }
                    Err(error) => return Err(map_reqwest_send_error(error)),
                }
            };
            ProxyResponse::Reqwest(reqwest_resp)
        } else {
            // HTTP 代理或直连：走 hyper raw write（保持 header 大小写）
            // 如果有 HTTP 代理，hyper_client 会用 CONNECT 隧道穿过代理
            let uri: http::Uri = url.parse().map_err(|e| {
                ProxyError::ForwardFailed(format!("Invalid upstream URL ({target_for_log}): {e}"))
            })?;
            let send = crate::proxy::hyper_client::send_request(
                uri,
                target_for_log,
                method.clone(),
                headers,
                extensions.clone(),
                body_bytes,
                send_timeout,
                upstream_proxy_url.as_deref(),
            );
            if let Some(deadline) = effective_deadline {
                tokio::time::timeout_at(deadline, send)
                    .await
                    .map_err(|_| {
                        ProxyError::Timeout("Upstream response header deadline elapsed".into())
                    })??
            } else {
                send.await?
            }
        })
    }
}
