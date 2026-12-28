use std::env;

mod microsandbox;
mod testbed;
pub(crate) mod workers;

pub use microsandbox::MicrosandboxIsolation;
pub use testbed::TestbedIsolation;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IsolationBackend {
    Microsandbox,
    Testbed,
}

impl IsolationBackend {
    pub fn from_env_var() -> Self {
        match env::var("ALTITUDE_ISOLATION").as_deref() {
            Ok("testbed") => Self::Testbed,
            _ => Self::Microsandbox,
        }
    }
}
