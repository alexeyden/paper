use crate::{
    live,
    search::Direction,
    toc::{IndexJob, Target},
};
use anyhow::Result;
use paper_blocks::Transcript;
use paper_core::{ids::SessionId, rpc::HISTORY_WINDOW};
use paper_ui::{
    layout::{Geometry, Layout},
    search::Text,
    sheet::BlockId,
};
use std::collections::HashMap;
use tokio::{sync::watch, task::JoinHandle};

const OVERLAP: u64 = HISTORY_WINDOW / 2;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Position {
    Anchor,
    Later,
    First,
    Last,
    Match(Direction),
    Contents(Target),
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
    pub(crate) advance: f64,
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
        self.advance = 0.0;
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
    pub(crate) fn later(
        &mut self,
        tail: &Transcript,
        rows: usize,
        next_response: Option<u64>,
        anchor: Option<u64>,
        prefetch: bool,
    ) -> bool {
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
            .min(anchor.map_or(u64::MAX, |sequence| sequence.saturating_sub(1)))
            .max(window.before);
        if window.sequence == tail.sequence || (!prefetch && after >= tail.before) {
            return true;
        }
        let through = next_response
            .map_or_else(
                || {
                    window
                        .sequence
                        .saturating_add(paper_core::rpc::HISTORY_PAGE)
                },
                |sequence| sequence.saturating_add(OVERLAP),
            )
            .min(tail.sequence);
        if let Some(token) = self.token.clone() {
            let mut current = window.clone();
            current.trim_before(after);
            self.job = Some((
                Position::Later,
                tokio::spawn(async move {
                    live::extend_history(current, token, through)
                        .await
                        .map(|(transcript, preferences)| Some((transcript, preferences, None)))
                }),
            ));
        }
        false
    }

    pub(crate) fn cancel_later(&mut self) {
        if matches!(self.job, Some((Position::Later, _))) {
            self.cancel();
        }
    }

    pub(crate) fn advance_when_loaded(&mut self, rows: f64, page: f64) {
        if matches!(self.job, Some((Position::Later, _))) {
            self.advance = (self.advance + rows).min(page);
        }
    }

    pub(crate) fn first(&mut self, tail: &Transcript) {
        self.cancel();
        self.request(tail, 0, tail.sequence.min(HISTORY_WINDOW), Position::First);
    }

    pub(crate) fn contents(&self, tail: &Transcript) -> Option<IndexJob> {
        if tail.before == 0 {
            return None;
        }
        let token = self.token.clone()?;
        let session = tail.session.clone();
        let through = tail.sequence;
        let (progress, updates) = watch::channel(0);
        Some(IndexJob {
            task: tokio::spawn(live::contents(session, token, through, progress)),
            progress: updates,
        })
    }

    pub(crate) fn jump(&mut self, tail: &Transcript, target: Target) {
        self.cancel();
        let through = target
            .through
            .max(target.sequence.saturating_add(HISTORY_WINDOW));
        self.request(
            tail,
            target.sequence.saturating_sub(1),
            through.min(tail.sequence),
            Position::Contents(target),
        );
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
