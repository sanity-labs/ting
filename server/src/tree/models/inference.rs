//! Only inference can be resubmitted. Keep provider bodies, headers and
//! transport errors out of the database, logs and automation results.
use super::*;
use rig_core::{
    driver::{Backoff, RetryPolicy},
    error::ProviderError,
};

pub(crate) const QUICK_RETRIES: u32 = 3;

pub(crate) type Reply<T> = std::result::Result<T, Failure>;

#[derive(Debug)]
pub(crate) struct Failure {
    pub error: Error,
    pub delay: Option<Duration>,
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self { error, delay: None }
    }
}

// Use Rig's retry policy at the durable boundary. Each attempt releases
// its worker, even for short waits, and rechecks authority on admission.
pub(crate) fn classify(e: ProviderError, retries: u32) -> Failure {
    let class = e.failure_class();
    let policy = RetryPolicy::new(QUICK_RETRIES);
    let delay = policy.allows(class).then(|| {
        let (policy, index) = if retries < policy.retries {
            (policy, retries)
        } else {
            let index = retries - policy.retries;
            (
                policy.with_backoff(Backoff::exponential(
                    Duration::from_secs(5),
                    Duration::from_secs(300),
                )),
                index,
            )
        };
        let base = policy.backoff.delay(index);
        let jitter = Duration::from_millis(OsRng.gen_range(0..=base.as_millis() as u64 / 4));
        (base + jitter).max(policy.delay_for(&e, index, SystemTime::now()))
    });
    let status = e.provider_response_status().map(|s| s.as_u16());
    // Rig retains the transport error as a source. Only expose its category:
    // formatting the source could disclose the provider URL or credentials.
    let timed_out =
        std::iter::successors(std::error::Error::source(&e), |err| err.source()).any(|err| {
            err.downcast_ref::<reqwest::Error>()
                .is_some_and(reqwest::Error::is_timeout)
        });
    let reason = match status {
        Some(code) => format!("Provider returned HTTP {code} ({class})"),
        None if timed_out => format!("Model request timed out ({class})"),
        None => format!("Model request failed ({class})"),
    };
    Failure {
        error: Error(status.unwrap_or(502), "model_error", reason),
        delay,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn timed_out_post_is_transient() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let err = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .post(format!("http://{}", listener.local_addr().unwrap()))
            .timeout(Duration::from_millis(50))
            .send()
            .await
            .unwrap_err();
        assert!(err.is_timeout());
        let e = ProviderError::Http(Arc::new(rig_reqwest::from_reqwest(err)));
        let failure = classify(e, 0);
        assert!(failure.delay.is_some());
        assert_eq!(failure.error.2, "Model request timed out (transport)");
    }

    #[test]
    fn transient_waits_back_off_and_permanent_errors_stop() {
        for status in [408, 429, 500, 502, 503, 504] {
            let e = || {
                ProviderError::from_http_response(StatusCode::from_u16(status).unwrap(), "private")
            };
            assert!(classify(e(), 0).delay.is_some(), "{status}");
            assert!(classify(e(), 3).delay.unwrap() >= Duration::from_secs(5));
            assert!(classify(e(), 100).delay.unwrap() <= Duration::from_secs(375));
        }
        for status in [400, 401, 403, 404, 422] {
            let e =
                ProviderError::from_http_response(StatusCode::from_u16(status).unwrap(), "private");
            assert!(classify(e, 0).delay.is_none());
        }
        let e = ProviderError::from_http_response(
            StatusCode::TOO_MANY_REQUESTS,
            r#"{"error":{"code":"insufficient_quota"}}"#,
        );
        assert!(classify(e, 0).delay.is_none());
    }
}
