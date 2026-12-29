use super::{draft::DraftPane, *};
use paper_core::{notes, session::Draft};
use std::fs;

#[derive(Default)]
pub(super) struct SidePanel {
    pub draft: DraftPane,
    notes: DraftPane,
    pub showing_notes: bool,
}

impl SidePanel {
    pub fn active(&self) -> &DraftPane {
        if self.showing_notes {
            &self.notes
        } else {
            &self.draft
        }
    }

    pub fn active_mut(&mut self) -> &mut DraftPane {
        if self.showing_notes {
            &mut self.notes
        } else {
            &mut self.draft
        }
    }

    pub fn attach(&mut self, state: &Path, session: &str) -> Result<()> {
        if self.draft.dir.file_name().is_some_and(|id| id == session) {
            return Ok(());
        }
        *self = Self::default();
        self.draft.attach(state, session)?;
        self.poll();
        Ok(())
    }

    pub fn poll(&mut self) -> bool {
        if self.draft.dir.as_os_str().is_empty() {
            return false;
        }
        let mut changed = self.draft.poll();
        let path = self.draft.dir.join(notes::FILE);
        if self.notes.config.is_none() && path.is_file() {
            self.notes.open(Draft {
                path,
                visible: true,
                percent: 50,
            });
            changed = true;
        }
        let visible = self.notes.config.is_some() && self.draft.dir.join("notes.visible").exists();
        if self.showing_notes != visible {
            self.active_mut().blur();
            self.showing_notes = visible;
            changed = true;
        }
        if visible {
            self.notes.config.as_mut().unwrap().percent =
                self.draft.config.as_ref().map_or(50, |d| d.percent);
            changed |= self.notes.refresh();
        }
        changed
    }

    pub fn tabs(&self) -> bool {
        self.draft.config.is_some() && self.notes.config.is_some()
    }

    pub fn select(&mut self, notes: bool) -> Result<()> {
        let marker = self.draft.dir.join("notes.visible");
        if notes {
            notes::create(&self.draft.dir)?;
            fs::write(marker, [])?;
        } else if marker.try_exists()? {
            fs::remove_file(marker)?;
        }
        self.poll();
        Ok(())
    }

    pub fn show_draft(&mut self) -> Result<()> {
        if self.draft.config.as_ref().is_some_and(|d| !d.visible) {
            self.draft.command("", Path::new(""))?;
        }
        self.select(false)
    }

    pub fn draft_command(&mut self, arg: &str, cwd: &Path) -> Result<String> {
        if self.showing_notes && arg.is_empty() && self.tabs() {
            self.show_draft()?;
            return Ok("Draft shown".into());
        }
        let message = self.draft.command(arg, cwd)?;
        if arg != "close" {
            self.select(false)?;
        }
        Ok(message)
    }

    pub fn notes_command(&mut self, arg: &str, cwd: &Path) -> Result<String> {
        if arg.is_empty() || arg == "edit" {
            let show = arg == "edit" || !self.showing_notes;
            self.select(show)?;
            return Ok(if show {
                "Session notes"
            } else {
                "Notes hidden"
            }
            .into());
        }
        let path = arg
            .strip_prefix("export ")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("Use /notes, /notes edit or /notes export PATH")?;
        let source = fs::read_to_string(self.draft.dir.join(notes::FILE))
            .context("No session notes to export")?;
        let destination = cwd.join(path);
        let parent = destination.parent().context("Invalid export path")?;
        fs::create_dir_all(parent)?;
        let tmp = tempfile::NamedTempFile::new_in(parent)?;
        fs::write(tmp.path(), source)?;
        tmp.persist_noclobber(destination)
            .context("Could not export notes to a new file")?;
        Ok(format!("Notes exported to {path}"))
    }
}
