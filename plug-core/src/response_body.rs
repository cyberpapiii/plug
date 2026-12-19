/// A chunked response may have no Content-Length. Enforce the limit while
/// reading and report truncation separately so callers can reject partial data.
pub(crate) async fn read_up_to(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<(Vec<u8>, bool), reqwest::Error> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        let remaining = limit - body.len();
        if chunk.len() > remaining {
            body.extend_from_slice(&chunk[..remaining]);
            return Ok((body, true));
        }
        body.extend_from_slice(&chunk);
    }
    Ok((body, false))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_response_is_read_only_up_to_the_limit() {
        let response = |body: &'static str| reqwest::Response::from(http::Response::new(body));
        assert_eq!(
            read_up_to(response("short"), 16).await.unwrap(),
            (b"short".to_vec(), false)
        );
        assert_eq!(
            read_up_to(response("exactly-16-bytes"), 16).await.unwrap(),
            (b"exactly-16-bytes".to_vec(), false)
        );
        assert_eq!(
            read_up_to(response("longer than the limit"), 6)
                .await
                .unwrap(),
            (b"longer".to_vec(), true)
        );
    }
}
