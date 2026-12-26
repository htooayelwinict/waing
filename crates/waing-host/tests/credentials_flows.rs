//! Credential sign-in, refresh and storage against loopback fakes, in one binary
//! so the hygiene test can rerun all of it and grep the output for secrets.
mod credentials_support;
#[path = "credentials_flows/hygiene.rs"]
mod hygiene;
#[path = "credentials_flows/login.rs"]
mod login;
#[path = "credentials_flows/refresh.rs"]
mod refresh;
#[path = "credentials_flows/storage.rs"]
mod storage;
