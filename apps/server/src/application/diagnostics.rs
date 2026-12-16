use anyhow::Error;

#[derive(Debug)]
pub(super) struct ConflictingLyrics(pub String);

impl std::fmt::Display for ConflictingLyrics {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            out,
            "Multiple sidecars claim the same language and format at {:?}",
            self.0
        )
    }
}

impl std::error::Error for ConflictingLyrics {}

const MESSAGE_LIMIT: usize = 600;
const CAUSE_LIMIT: usize = 200;
const SEPARATOR: &str = " · ";

/// Retain useful causes without exposing request URLs or raw response content.
pub(crate) fn error_message(error: &Error) -> String {
    let mut messages = Vec::new();
    for cause in error.chain() {
        // Database drivers can put connection parameters and row values in nested errors.
        if let Some(database) = cause.downcast_ref::<sqlx::Error>() {
            let message = match database {
                sqlx::Error::Database(error) => match error.code() {
                    Some(code) => format!("Database error ({code}): {}", error.message()),
                    None => format!("Database error: {}", error.message()),
                },
                sqlx::Error::Configuration(_) => {
                    "Could not configure the database connection".into()
                }
                sqlx::Error::Tls(_) => "Could not establish a secure database connection".into(),
                sqlx::Error::ColumnDecode { index, .. } => {
                    format!("Could not read database column {index}")
                }
                sqlx::Error::Encode(_) | sqlx::Error::Decode(_) => {
                    "Could not encode or decode database data".into()
                }
                _ => database.to_string(),
            };
            messages.extend(clean_message(&message));
            break;
        }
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
        if let Some(message) = clean_message(&message)
            && messages.last() != Some(&message)
        {
            messages.push(message);
        }
    }
    let message = messages.join(SEPARATOR);
    if message.chars().count() <= MESSAGE_LIMIT {
        return message;
    }
    let Some(cause) = messages.pop().filter(|_| !messages.is_empty()) else {
        return truncate(&message, MESSAGE_LIMIT);
    };
    // Keep the actual cause visible even when the path or other context is long.
    let cause = truncate(&cause, CAUSE_LIMIT);
    let context_limit = MESSAGE_LIMIT - cause.chars().count() - SEPARATOR.chars().count();
    let context = truncate(&messages.join(SEPARATOR), context_limit);
    format!("{context}{SEPARATOR}{cause}")
}

fn clean_message(message: &str) -> Option<String> {
    let message = message
        .split_whitespace()
        .map(|word| if word.contains("://") { "[URL]" } else { word })
        .collect::<Vec<_>>()
        .join(" ")
        .replace(char::is_control, "");
    (!message.is_empty()).then_some(message)
}

fn truncate(message: &str, limit: usize) -> String {
    match message.char_indices().nth(limit) {
        Some(_) => {
            let end = message.char_indices().nth(limit - 1).unwrap().0;
            format!("{}…", &message[..end])
        }
        None => message.to_owned(),
    }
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

    #[test]
    fn long_paths_keep_the_filesystem_cause_visible() {
        let error = anyhow::Error::from(rustix::io::Errno::ACCESS);
        let cause = error.to_string();
        let long = error.context(format!("Move music to {}", "专辑/".repeat(300)));
        let message = error_message(&long);
        assert!(message.starts_with("Move music to 专辑/"));
        assert!(message.ends_with(&cause));
        assert_eq!(message.chars().count(), 600);
    }
}
