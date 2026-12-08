use crate::{live, search::Direction};
use anyhow::Result;
use paper_blocks::Transcript;
use paper_core::{ids::SessionId, rpc::HISTORY_WINDOW};
use paper_ui::{
    layout::{Geometry, Layout},
    search::Text,
    sheet::BlockId,
};
use std::collections::HashMap;
use tokio::task::JoinHandle;

const OVERLAP: u64 = HISTORY_WINDOW / 2;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Position {
    Anchor,
    First,
    Last,
    Match(Direction),
}

type Loaded = (Transcript, HashMap<String, bool>, Option<BlockId>);
type Job = JoinHandle<Result<Option<Loaded>>>;

#[derive(Default)]
pub(crate) struct History {
    pub(crate) window: Option<Transcript>,
    pub(crate) preferences: HashMap<String, bool>,
    token: Option<SessionId>,
    job: Option<(Position, Job)>,
    pub(crate) trim_at: u64,
}

impl History {
    pub(crate) fn reset(&mut self, token: Option<SessionId>, before: u64) {
        self.cancel();
        *self = Self {
            token,
            trim_at: before + 2 * HISTORY_WINDOW,
            ..Self::default()
        };
    }

    pub(crate) fn token(&mut self, token: SessionId) {
        self.token = Some(token);
    }

    pub(crate) fn displaying<'a>(&'a self, tail: &'a Transcript) -> &'a Transcript {
        self.window.as_ref().unwrap_or(tail)
    }

    pub(crate) fn trim_due(&self, sequence: u64) -> bool {
        self.token.is_some() && sequence >= self.trim_at
    }

    pub(crate) fn loading(&self) -> bool {
        self.job.is_some()
    }

    pub(crate) fn paged(&self, tail: &Transcript) -> bool {
        self.token.is_some() && tail.before != 0
    }

    pub(crate) fn cancel_search(&mut self) {
        if matches!(self.job, Some((Position::Match(_), _))) {
            self.cancel();
        }
    }

    pub(crate) fn cancel(&mut self) {
        if let Some((_, job)) = self.job.take() {
            job.abort();
        }
    }

    fn request(&mut self, tail: &Transcript, after: u64, through: u64, position: Position) {
        if self.job.is_some() || after >= through {
            return;
        }
        if let Some(token) = self.token.clone() {
            let session = tail.session.clone();
            self.job = Some((
                position,
                tokio::spawn(async move {
                    live::history(session, token, after, through, None)
                        .await
                        .map(|(transcript, preferences)| Some((transcript, preferences, None)))
                }),
            ));
        }
    }

    pub(crate) fn earlier(&mut self, tail: &Transcript) {
        let view = self.displaying(tail);
        let before = view.before;
        if before == 0 || self.job.is_some() {
            return;
        }
        if let Some(token) = self.token.clone() {
            let session = tail.session.clone();
            let mut current = view.clone();
            self.job = Some((
                Position::Anchor,
                tokio::spawn(async move {
                    let start =
                        live::activity_start(session.clone(), token.clone(), before).await?;
                    let (older, preferences) =
                        live::history(session, token, start, before, None).await?;
                    let merged = current.prepend_history(older);
                    Ok(Some((current, preferences, merged)))
                }),
            ));
        }
    }

    // Returns true when the latest window already contains the desired range.
    pub(crate) fn later(&mut self, tail: &Transcript, rows: usize) -> bool {
        let Some(window) = &self.window else {
            return false;
        };
        let overlap = window.sequence.saturating_sub(OVERLAP);
        let blocks = window.blocks();
        let after = blocks
            .get(blocks.len().saturating_sub(rows + 1))
            .map_or(overlap, |block| {
                overlap.min(block.id.sequence.saturating_sub(1))
            })
            .max(window.before);
        if after >= tail.before || window.sequence == tail.sequence {
            return true;
        }
        self.request(
            tail,
            after,
            (window.sequence + OVERLAP).min(tail.sequence),
            Position::Anchor,
        );
        false
    }

    pub(crate) fn first(&mut self, tail: &Transcript) {
        self.cancel();
        self.request(tail, 0, tail.sequence.min(HISTORY_WINDOW), Position::First);
    }

    pub(crate) fn search(
        &mut self,
        tail: &Transcript,
        query: String,
        direction: Direction,
        geometry: Geometry,
    ) {
        let Some(token) = self.token.clone() else {
            return;
        };
        let view = self.displaying(tail);
        let mut segments = [(0, view.before), (view.sequence, tail.sequence)];
        if direction == Direction::Later {
            segments.reverse();
        }
        let session = tail.session.clone();
        self.cancel();
        self.job = Some((
            Position::Match(direction),
            tokio::spawn(async move {
                for (mut start, mut end) in segments {
                    while start < end {
                        let (after, through) = match direction {
                            Direction::Earlier => {
                                (end.saturating_sub(HISTORY_WINDOW).max(start), end)
                            }
                            Direction::Later => (start, (start + HISTORY_WINDOW).min(end)),
                        };
                        let (window, preferences) =
                            live::history(session.clone(), token.clone(), after, through, None)
                                .await?;
                        if window.blocks().iter().any(|block| {
                            Text::new(Layout::search_source(block, geometry))
                                .matches(&query)
                                .next()
                                .is_some()
                        }) {
                            return Ok(Some((window, preferences, None)));
                        }
                        match direction {
                            Direction::Earlier => end = after,
                            Direction::Later => start = through,
                        }
                    }
                }
                Ok(None)
            }),
        ));
    }

    pub(crate) async fn complete(&mut self) -> (Position, Result<Option<Loaded>>) {
        if let Some((position, job)) = &mut self.job {
            let result = job
                .await
                .map_err(anyhow::Error::from)
                .and_then(|result| result);
            let position = *position;
            self.job = None;
            (position, result)
        } else {
            std::future::pending().await
        }
    }
}
