use crate::ids::GoalId;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TodoItem {
    pub id: String,
    pub text: String,
    pub status: TodoStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalStatus {
    Active,
    Completed,
    Cleared,
    BudgetExhausted,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Goal {
    pub version: u32,
    pub id: GoalId,
    pub text: String,
    pub token_budget: Option<u64>,
    pub tokens_used: u64,
    pub estimated_tokens: u64,
    pub status: GoalStatus,
}

impl Goal {
    pub fn remaining(&self) -> Option<u64> {
        self.token_budget
            .map(|budget| budget.saturating_sub(self.tokens_used))
    }

    pub fn overrun(&self) -> u64 {
        self.token_budget
            .map_or(0, |budget| self.tokens_used.saturating_sub(budget))
    }

    pub fn charge(&mut self, tokens: u64, estimated: bool) {
        self.tokens_used = self.tokens_used.saturating_add(tokens);
        if estimated {
            self.estimated_tokens = self.estimated_tokens.saturating_add(tokens);
        }
        if self.status == GoalStatus::Active && self.remaining() == Some(0) {
            self.status = GoalStatus::BudgetExhausted;
        }
    }
}
