use serde::{Deserialize, Serialize};
use uuid::Uuid;

macro_rules! id {
    ($name:ident) => {
        #[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub String);
    };
}

id!(SessionId);
id!(TurnId);
id!(ToolCallId);
id!(ScheduleId);
id!(InputId);
id!(QuestionId);
id!(GoalId);
id!(MonitorId);

impl SessionId {
    pub fn fresh() -> Self {
        Self(format!("ses_{}", Uuid::new_v4().simple()))
    }
}

impl TurnId {
    pub fn fresh() -> Self {
        Self(format!("turn_{}", Uuid::new_v4().simple()))
    }
}
id!(MessageId);
id!(ClaimId);
id!(WaitId);
