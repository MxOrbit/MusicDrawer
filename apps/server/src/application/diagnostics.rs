use anyhow::Error;

/// Retain useful causes without exposing request URLs or raw response content.
pub(crate) fn error_message(error: &Error) -> String {
    let mut messages = Vec::new();
    for cause in error.chain().take(5) {
        let message = if let Some(http) = cause.downcast_ref::<reqwest::Error>() {
            if let Some(status) = http.status() {
                format!("HTTP {}", status.as_u16())
            } else if http.is_timeout() {
                "The request timed out".into()
            } else if http.is_connect() {
                "Could not connect to the service".into()
            } else {
                "The service request could not be completed".into()
            }
        } else if let Some(json) = cause.downcast_ref::<serde_json::Error>() {
            format!(
                "Unexpected response data at line {}, column {}",
                json.line(),
                json.column()
            )
        } else {
            cause.to_string()
        };
        let message = message
            .split_whitespace()
            .map(|word| if word.contains("://") { "[URL]" } else { word })
            .collect::<Vec<_>>()
            .join(" ");
        if !message.is_empty() && messages.last() != Some(&message) {
            messages.push(message);
        }
    }
    messages
        .join(" · ")
        .chars()
        .filter(|character| !character.is_control())
        .take(600)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::error_message;

    #[test]
    fn omits_request_urls_and_response_values() {
        let request =
            anyhow::anyhow!("Could not read https://example.invalid/metadata?token=private-value");
        assert_eq!(error_message(&request), "Could not read [URL]");

        let json = serde_json::from_str::<u32>(r#""private-value""#).unwrap_err();
        let message = error_message(&json.into());
        assert!(message.starts_with("Unexpected response data"));
        assert!(!message.contains("private-value"));
    }
}
