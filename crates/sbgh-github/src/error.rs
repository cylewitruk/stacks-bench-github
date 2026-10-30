use thiserror::Error;

pub type GitHubResult<T> = std::result::Result<T, GitHubError>;

/// Failures exposed by the GitHub contract and its concrete adapter.
#[derive(Debug, Error)]
pub enum GitHubError {
    /// Invalid contract input or provider response. Converts to
    /// [`sbgh_core::Error::Config`] to preserve the application classification.
    #[error("configuration error: {0}")]
    Config(String),

    /// Adapter bootstrap/authentication configuration. Converts to
    /// [`sbgh_core::Error::Other`], matching the pre-extraction boundary.
    #[error("GitHub adapter configuration error: {0}")]
    AdapterConfig(String),

    /// The PR remains addressable but its source repository has been deleted.
    #[error("PR head repository no longer exists")]
    OrphanedPullRequestHead,

    #[error("invalid command: {0}")]
    InvalidCommand(String),

    #[error("GitHub API error: {0}")]
    Api(String),

    /// Provider response retaining the HTTP classification for retry decisions.
    #[error("GitHub API returned HTTP {status}: {message}")]
    Response {
        /// HTTP status code returned by GitHub.
        status: u16,
        /// Provider diagnostic text.
        message: String,
    },

    #[error("GitHub signing error: {0}")]
    Jwt(#[from] jsonwebtoken::errors::Error),

    #[error("GitHub HTTP error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("invalid GitHub HTTP header: {0}")]
    Header(#[from] reqwest::header::InvalidHeaderValue),

    #[error("GitHub credential I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl From<octocrab::GitHubError> for GitHubError {
    fn from(error: octocrab::GitHubError) -> Self {
        Self::Response {
            status: error.status_code.as_u16(),
            message: error.to_string(),
        }
    }
}

impl From<octocrab::Error> for GitHubError {
    fn from(error: octocrab::Error) -> Self {
        match error {
            octocrab::Error::GitHub { source, .. } => (*source).into(),
            other => Self::Other(anyhow::Error::new(other)),
        }
    }
}

impl From<GitHubError> for sbgh_core::Error {
    fn from(error: GitHubError) -> Self {
        match error {
            GitHubError::Config(message) => Self::Config(message),
            GitHubError::InvalidCommand(message) => Self::InvalidCommand(message),
            other => Self::Other(anyhow::Error::new(other)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::GitHubError;

    #[test]
    fn configuration_errors_preserve_core_classification() {
        let error = sbgh_core::Error::from(GitHubError::Config("bad repository".into()));
        assert!(
            matches!(error, sbgh_core::Error::Config(ref message) if message == "bad repository")
        );
    }

    #[test]
    fn command_errors_preserve_core_classification() {
        let error = sbgh_core::Error::from(GitHubError::InvalidCommand("bad token".into()));
        assert!(
            matches!(error, sbgh_core::Error::InvalidCommand(ref message) if message == "bad token")
        );
    }

    #[test]
    fn provider_errors_remain_generic_core_failures() {
        let error = sbgh_core::Error::from(GitHubError::Api("rate limited".into()));
        assert!(matches!(error, sbgh_core::Error::Other(_)));
        assert_eq!(error.to_string(), "GitHub API error: rate limited");
    }

    #[test]
    fn adapter_configuration_errors_remain_generic_core_failures() {
        let error = sbgh_core::Error::from(GitHubError::AdapterConfig("bad key".into()));
        assert!(matches!(error, sbgh_core::Error::Other(_)));
        assert_eq!(error.to_string(), "GitHub adapter configuration error: bad key");
    }
    /// Exercise the real HTTP adapter error path, not just a constructed domain error.
    #[tokio::test]
    async fn provider_status_survives_adapter_conversion() {
        use crate::IntoGitHubResult as _;
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let _ = rustls::crypto::ring::default_provider().install_default();
        for status in [404, 410, 422] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0u8; 4096];
                let mut received = 0;
                while !request[..received].ends_with(b"\r\n\r\n") {
                    let count = stream
                        .read(&mut request[received..])
                        .unwrap();
                    assert!(count > 0, "request ended before its headers");
                    received += count;
                }
                let body = r#"{"message":"comparison target unavailable"}"#;
                write!(stream, "HTTP/1.1 {status} Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            });
            let client = octocrab::Octocrab::builder()
                .base_uri(format!("http://{address}"))
                .unwrap()
                .build()
                .unwrap();
            let response: Result<serde_json::Value, _> = client
                .get("/lookup", None::<&()>)
                .await;
            let error = response.github().unwrap_err();
            server.join().unwrap();
            std::assert_matches!(error, GitHubError::Response { status: actual, .. } if actual == status);
        }
    }
}
