//! Private managed-owner operations. No variant can carry an access
//! token, authorization code, callback URI or arbitrary provider request.
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Status,
    Search {
        account: String,
        query: String,
    },
    Setup {
        file: String,
        project: String,
    },
    Remember { account: String, setup: String },
    Connect {
        account: String,
        setup: String,
    },
    Disconnect {
        account: String,
    },
    Allow {
        bot: String,
        account: String,
    },
    Create {
        bot: String,
        account: String,
        sender: String,
        request: String,
    },
    Watch {
        action: Action,
        watch: String,
    },
    Activity {
        item: String,
    },
}
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Status,
    Enable,
    EnableUnattended,
    ContinueUnattended,
    Pause,
    Remove,
    Continue,
    Baseline,
}
