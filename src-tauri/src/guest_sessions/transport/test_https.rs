//! Only compiled into the app's test binary. No environment or process-wide roots.
use super::{Client, Failure, REQUEST_TIMEOUT, Url};
use launcher_core::{TaskErrorCode, task_failure};
use mossbridge_protocol::v2::{DISCOVERY_PATH, ServerDescriptor};
use std::collections::HashMap;

#[derive(Default)]
pub(crate) struct TestHttps(HashMap<String, Client>);

impl TestHttps {
    pub(crate) fn bind(&mut self, port: u16, ca: &[u8]) {
        assert_ne!(port, 0);
        let origin = format!("https://127.0.0.1:{port}");
        let client = Client::builder()
            .https_only(true)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .pool_max_idle_per_host(0)
            .timeout(REQUEST_TIMEOUT)
            .tls_built_in_root_certs(false)
            .add_root_certificate(reqwest::Certificate::from_pem(ca).expect("test CA"))
            .build()
            .expect("test HTTPS client");
        assert!(self.0.insert(origin, client).is_none());
    }

    pub(crate) fn client(&self, origin: &str) -> Result<&Client, Failure> {
        self.0.get(origin).ok_or(Failure::Source)
    }

    pub(crate) fn discover(
        &self,
        origin: &str,
        expected: Option<&str>,
    ) -> anyhow::Result<ServerDescriptor> {
        let client = self
            .client(origin)
            .map_err(|_| task_failure(TaskErrorCode::Security, "Outside test origin"))?;
        let url = Url::parse(origin)?.join(DISCOVERY_PATH)?;
        let response = client
            .get(url)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .map_err(|_| task_failure(TaskErrorCode::Network, "Test HTTPS connection failed"))?;
        launcher_core::server_discovery::validate_discovery_response(response, expected)
    }
}
