//! Agent choices are persisted as metadata. Only the host adapter selects an executor.
use super::{BotLaunch, Host, Result, Scope, fault, known_choice, require_owner, storage};
use rusqlite::{Connection, params};
use std::collections::BTreeMap;

// The picker and send contract count UTF-16 code units.
fn choice(value: &str, limit: usize) -> bool {
    !value.is_empty() && !value.contains('\0') && value.encode_utf16().count() <= limit
}

impl BotLaunch {
    /// Validate the complete picker input, then keep only choices that can seed a chat.
    /// Permission is managed separately and cannot be smuggled into a default launch.
    pub fn from_choices(
        agent: &str,
        model: Option<&str>,
        options: &BTreeMap<String, String>,
    ) -> Result<Self> {
        if options.len() > 32 || model.is_some_and(|m| !choice(m, 256)) {
            return Err(fault("invalid_request"));
        }
        for (key, value) in options {
            let allowed = match key.as_str() {
                "agentId" | "model" | "permissionMode" | "constructor" | "prototype" | "__proto__" => false,
                "fastMode" => matches!(value.as_str(), "true" | "false"),
                "interactionMode" => matches!(value.as_str(), "default" | "plan"),
                "effort" | "personality" | "serviceTier" => choice(value, 64),
                _ => choice(key, 512) && choice(value, 512),
            };
            if !allowed {
                return Err(fault("invalid_request"));
            }
        }
        let seed = |key: &str| options.get(key).filter(|v| !v.trim().is_empty()).cloned();
        let launch = Self {
            agent: agent.to_owned(),
            model: model.filter(|m| !m.trim().is_empty()).map(str::to_owned),
            effort: seed("effort"),
            fast_mode: options.get("fastMode").map(|v| v == "true"),
            service_tier: seed("serviceTier"),
            ..Self::default()
        };
        launch.validate()?;
        Ok(launch)
    }

    pub fn validate(&self) -> Result<()> {
        if !known_choice(&self.agent) {
            return Err(fault("unsupported_agent"));
        }
        for (value, limit) in [
            (&self.model, 256),
            (&self.effort, 64),
            (&self.service_tier, 64),
        ] {
            if value.as_deref().is_some_and(|v| v.trim().is_empty() || !choice(v, limit)) {
                return Err(fault("invalid_request"));
            }
        }
        Ok(())
    }

    pub(super) fn save_options(&self, db: &Connection, bot: &str) -> Result<()> {
        db.execute(
            "INSERT OR REPLACE INTO bot_launch_options(bot,fast_mode,service_tier) VALUES(?,?,?)",
            params![bot, self.fast_mode, self.service_tier],
        )
        .map_err(storage)?;
        Ok(())
    }
}

impl Host {
    /// Replace just the selected agent and its launch. Omitted options clear
    /// old defaults. The template, reviewed skills and repositories stay put.
    pub fn update_bot_setup(&self, scope: &Scope, launch: &BotLaunch) -> Result<()> {
        launch.validate()?;
        self.identity_tx(&scope.bot, |db| {
            require_owner(db, scope)?;
            db.execute(
                "INSERT INTO bot_launch(bot,agent,model,effort,skills,projects)
                 VALUES(?,?,?,?,'[]','[]') ON CONFLICT(bot) DO UPDATE SET
                 agent=excluded.agent,model=excluded.model,effort=excluded.effort",
                params![scope.bot, launch.agent, launch.model, launch.effort],
            )
            .map_err(storage)?;
            launch.save_options(db, &scope.bot)
        })
    }
}
