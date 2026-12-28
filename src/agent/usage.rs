use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskUsage {
    // Micro-dollars, because a turn can cost a fraction of a cent and a float in a
    // running total drifts.
    #[serde(default)]
    pub cost_usd_micros: i64,
    // Whether the provider priced the run itself, rather than the harness pricing it
    // from its own table. An estimate is shown as one.
    #[serde(default)]
    pub has_provider_cost: bool,
    // Whether this money is money: a harness prices a plan's turns at list rates
    // whether or not anything is being paid, so a run the account is not charged for
    // carries a number that is only what it would have cost.
    #[serde(default)]
    pub is_charged: bool,
}

impl TaskUsage {
    pub fn is_unpriced(&self) -> bool {
        self.cost_usd_micros == 0
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentUsage {
    pub cost_usd_micros: i64,
    pub has_provider_cost: bool,
    pub is_charged: bool,
}

impl AgentUsage {
    pub fn is_unpriced(&self) -> bool {
        self.cost_usd_micros == 0
    }

    pub fn since(&self, previous: &TaskUsage) -> Self {
        Self {
            cost_usd_micros: (self.cost_usd_micros - previous.cost_usd_micros).max(0),
            has_provider_cost: self.has_provider_cost,
            is_charged: self.is_charged,
        }
    }
}
