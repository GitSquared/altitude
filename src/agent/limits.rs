use serde::{Deserialize, Serialize};
use sqlx::Type;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(type_name = "TEXT", rename_all = "snake_case")]
pub enum AgentWindow {
    Session,
    Weekly,
    WeeklyOpus,
    WeeklySonnet,
    Overage,
    Other,
}

impl AgentWindow {
    pub fn word(&self) -> &'static str {
        match self {
            Self::Session => "5h",
            Self::Weekly => "weekly",
            Self::WeeklyOpus => "weekly Opus",
            Self::WeeklySonnet => "weekly Sonnet",
            Self::Overage => "usage credits",
            Self::Other => "usage",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentWindowReading {
    pub window: AgentWindow,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_percent: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageLimits {
    pub observed_at_ms: i64,
    #[serde(default)]
    pub windows: Vec<AgentWindowReading>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRefusal {
    Window {
        window: AgentWindow,
        clears_at_ms: i64,
    },
    Stopped {
        said: String,
    },
    SignIn {
        said: String,
        run_began_at_ms: i64,
    },
}

impl AgentRefusal {
    const GRACE_MS: i64 = 60_000;

    pub fn window(window: AgentWindow, clears_at_ms: i64) -> Self {
        Self::Window {
            window,
            clears_at_ms: clears_at_ms.saturating_add(Self::GRACE_MS),
        }
    }

    pub fn stopped(said: impl Into<String>) -> Self {
        Self::Stopped { said: said.into() }
    }
}
