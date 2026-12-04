use crate::ids::{GoalId, InputId, ScheduleId, SessionId};
use anyhow::{anyhow, ensure, Context, Result};
use chrono::{DateTime, Datelike, LocalResult, TimeZone, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerKind {
    Cron,
    Once,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleRequest {
    pub kind: TriggerKind,
    pub cron: Option<String>,
    pub at: Option<DateTime<Utc>>,
    pub timezone: Option<String>,
    #[serde(default)]
    pub catch_up: bool,
    pub prompt: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Schedule {
    pub version: u32,
    pub id: ScheduleId,
    pub session_id: SessionId,
    pub kind: TriggerKind,
    pub cron: Option<String>,
    pub timezone: String,
    pub catch_up: bool,
    pub prompt: String,
    pub next_due: DateTime<Utc>,
    pub goal_id: Option<GoalId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InputSource {
    User {
        intended_at: DateTime<Utc>,
    },
    Schedule {
        schedule_id: ScheduleId,
        intended_at: DateTime<Utc>,
        next_due: Option<DateTime<Utc>>,
        goal_id: Option<GoalId>,
    },
    Message {
        #[serde(default)]
        display_only: bool,
        #[serde(default)]
        goal_id: Option<GoalId>,
        id: crate::ids::MessageId,
        intended_at: DateTime<Utc>,
    },
    Session {
        origin: SessionId,
        intended_at: DateTime<Utc>,
    },
    Monitor {
        id: crate::ids::MonitorId,
        intended_at: DateTime<Utc>,
    },
}

impl InputSource {
    pub fn display_only(&self) -> bool {
        matches!(
            self,
            Self::Message {
                display_only: true,
                ..
            }
        )
    }

    pub fn goal_id(&self) -> Option<&GoalId> {
        match self {
            Self::Schedule { goal_id, .. } | Self::Message { goal_id, .. } => goal_id.as_ref(),
            Self::User { .. } | Self::Session { .. } | Self::Monitor { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum InputDelivery {
    Queued,
    Accepted { turn_id: crate::ids::TurnId },
    Settled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingInput {
    pub version: u32,
    pub id: InputId,
    pub session_id: SessionId,
    pub text: String,
    pub source: InputSource,
}

impl ScheduleRequest {
    pub fn prepare(self, session_id: SessionId, now: DateTime<Utc>) -> Result<Schedule> {
        ensure!(
            !self.prompt.trim().is_empty() && self.prompt.len() <= 128 * 1024,
            "Schedule prompt must contain 1 to 131072 bytes"
        );
        let timezone = self.timezone.unwrap_or_else(|| {
            std::env::var("TZ")
                .ok()
                .filter(|name| name.parse::<Tz>().is_ok())
                .or_else(|| iana_time_zone::get_timezone().ok())
                .unwrap_or_else(|| "UTC".into())
        });
        let tz: Tz = timezone
            .parse()
            .map_err(|_| anyhow!("Unknown timezone {timezone}"))?;
        let next_due = match (&self.kind, &self.cron, self.at) {
            (TriggerKind::Cron, Some(expression), None) => {
                Cron::parse(expression)?.next(now, tz)?
            }
            (TriggerKind::Once, None, Some(at)) if at > now => at,
            (TriggerKind::Once, None, Some(_)) => {
                return Err(anyhow!("One-shot time must be in the future"))
            }
            _ => return Err(anyhow!("Specify cron for kind cron or at for kind once")),
        };
        Ok(Schedule {
            version: 1,
            id: ScheduleId(format!("sch_{}", uuid::Uuid::new_v4().simple())),
            session_id,
            kind: self.kind,
            cron: self.cron,
            timezone,
            catch_up: self.catch_up,
            prompt: self.prompt,
            next_due,
            goal_id: None,
        })
    }
}

impl Schedule {
    pub fn next_after(&self, after: DateTime<Utc>) -> Result<Option<DateTime<Utc>>> {
        self.cron
            .as_ref()
            .map(|expression| {
                let tz = self
                    .timezone
                    .parse()
                    .map_err(|_| anyhow!("Invalid stored timezone"))?;
                Cron::parse(expression)?.next(after, tz)
            })
            .transpose()
    }

    pub fn input(&self, next_due: Option<DateTime<Utc>>) -> PendingInput {
        PendingInput {
            version: 1,
            id: InputId(format!(
                "input_{}_{}",
                self.id.0,
                self.next_due.timestamp_millis()
            )),
            session_id: self.session_id.clone(),
            text: self.prompt.clone(),
            source: InputSource::Schedule {
                schedule_id: self.id.clone(),
                intended_at: self.next_due,
                next_due,
                goal_id: self.goal_id.clone(),
            },
        }
    }
}

struct Cron([Field; 5]);

struct Field {
    allowed: Vec<u32>,
    starts_with_wildcard: bool,
}

impl Cron {
    fn parse(expression: &str) -> Result<Self> {
        let mut fields = expression.split_ascii_whitespace();
        let mut parsed = Vec::new();
        for (min, max) in [(0, 59), (0, 23), (1, 31), (1, 12), (0, 7)] {
            let field = fields.next().context("Cron requires five fields")?;
            let mut allowed = Vec::new();
            for part in field.split(',') {
                let (range, step) = match part.split_once('/') {
                    Some((range, step)) => {
                        (range, step.parse::<usize>().context("Invalid cron step")?)
                    }
                    None => (part, 1),
                };
                ensure!(step > 0, "Cron step must be positive");
                let (first, last) = match range {
                    "*" => (min, max),
                    range => match range.split_once('-') {
                        Some((start, end)) => (start.parse()?, end.parse()?),
                        None => {
                            let number = range.parse()?;
                            (number, number)
                        }
                    },
                };
                ensure!(
                    min <= first && first <= last && last <= max,
                    "Cron field is outside {min}–{max}"
                );
                allowed.extend((first..=last).step_by(step).map(|value| {
                    if max == 7 && value == 7 {
                        0
                    } else {
                        value
                    }
                }));
            }
            allowed.sort_unstable();
            allowed.dedup();
            parsed.push(Field {
                allowed,
                starts_with_wildcard: field.starts_with('*'),
            });
        }
        ensure!(fields.next().is_none(), "Cron requires five fields");
        Ok(Self(parsed.try_into().ok().expect("five fields")))
    }

    fn next(&self, after: DateTime<Utc>, tz: Tz) -> Result<DateTime<Utc>> {
        let [minute, hour, day, month, weekday] = &self.0;
        let local = after.with_timezone(&tz);
        let mut date = local.date_naive();
        for _ in 0..366 * 8 {
            let dom = day.allowed.contains(&date.day());
            let dow = weekday
                .allowed
                .contains(&date.weekday().num_days_from_sunday());
            let day_matches = if day.starts_with_wildcard || weekday.starts_with_wildcard {
                dom && dow
            } else {
                dom || dow
            };
            if day_matches && month.allowed.contains(&date.month()) {
                for &h in &hour.allowed {
                    for &m in &minute.allowed {
                        let wall = date.and_hms_opt(h, m, 0).expect("validated clock time");
                        let utc = match tz.from_local_datetime(&wall) {
                            LocalResult::None => continue,
                            LocalResult::Single(time) => time.with_timezone(&Utc),
                            LocalResult::Ambiguous(first, second) => {
                                first.min(second).with_timezone(&Utc)
                            }
                        };
                        if utc > after {
                            return Ok(utc);
                        }
                    }
                }
            }
            date = date.succ_opt().context("Cron date overflow")?;
        }
        Err(anyhow!("Cron has no matching minute in eight years"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_steps_preserve_cron_day_matching() {
        let monday: DateTime<Utc> = "2026-11-23T09:00:00Z".parse().unwrap();
        let next_monday: DateTime<Utc> = "2026-11-30T09:00:00Z".parse().unwrap();
        let next = |expression| {
            Cron::parse(expression)
                .unwrap()
                .next(monday, chrono_tz::UTC)
                .unwrap()
        };
        assert_eq!(next("0 9 * * 1"), next_monday);
        assert_eq!(next("0 9 */1 * 1"), next_monday);
        assert_eq!(next("0 9 30 * */1"), next_monday);
        let tuesday: DateTime<Utc> = "2026-11-24T09:00:00Z".parse().unwrap();
        assert_eq!(next("0 9 24 * 1"), tuesday);
    }

    #[test]
    fn spring_gap_and_autumn_repeat() {
        let cron = Cron::parse("30 2 * * *").unwrap();
        let tz = chrono_tz::Europe::Berlin;
        let next = |time: &str| cron.next(time.parse().unwrap(), tz).unwrap().to_rfc3339();
        assert_eq!(next("2026-03-28T01:30:00Z"), "2026-03-30T00:30:00+00:00");
        assert_eq!(next("2026-10-24T00:30:00Z"), "2026-10-25T00:30:00+00:00");
        assert_eq!(next("2026-10-25T00:30:00Z"), "2026-10-26T01:30:00+00:00");
        assert_eq!(next("2026-10-25T01:10:00Z"), "2026-10-26T01:30:00+00:00");
    }
}
