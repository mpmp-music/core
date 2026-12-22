use super::*;
use crate::metadata::artist_online::{Action, Input, Output, Update, Work};

impl Actor {
    pub(super) fn enqueue_artist(
        &mut self,
        work: Work,
        origin: Origin,
        receipt: &mut Receipt,
    ) -> Result<bool, ContractError> {
        let shared = self.metadata.shared.clone();
        shared.data().artist_allowed()?;
        let key = &work.input.evidence.key;
        if let Some(index) = self
            .metadata
            .artist_queue
            .iter()
            .enumerate()
            .filter(|(_, (task, _))| &task.work.input.evidence.key == key)
            .min_by_key(|(_, (task, _))| task.background())
            .map(|(index, _)| index)
        {
            let old = self.metadata.artist_queue[index].0.clone();
            if matches!(work.action, Action::Ensure)
                && old.work.input.evidence.input_hash == work.input.evidence.input_hash
                && old.work.input.evidence.choice_revision == work.input.evidence.choice_revision
            {
                if !work.background && old.background() {
                    let (task, _) = self
                        .metadata
                        .artist_queue
                        .remove(index)
                        .expect("existing job");
                    task.promote();
                    let insert = self
                        .metadata
                        .artist_queue
                        .iter()
                        .position(|(task, _)| {
                            task.background()
                                && !task.started.load(std::sync::atomic::Ordering::Acquire)
                        })
                        .unwrap_or(self.metadata.artist_queue.len());
                    self.metadata.artist_queue.insert(insert, (task, origin));
                    self.preempt_background_artist();
                    self.run_artist_front();
                }
                receipt.job = Some(old.id);
                return Ok(false);
            }
            if !old.background()
                && (!matches!(work.action, Action::Preview { .. })
                    || !matches!(old.work.action, Action::Preview { .. }))
            {
                self.cancel_artist_jobs(|t| !t.background() && &t.work.input.evidence.key == key);
            }
        }
        let limit = if work.background { 31 } else { 32 };
        if self.metadata.artist_queue.len() >= limit || self.metadata.artist_worker.is_none() {
            return Err(error(ErrorCode::JobBusy));
        }
        if self.metadata.pending.iter().any(|pending| {
            matches!(
                &pending.answer.command,
                Command::ClearMetadataCache | Command::SetMetadataNetwork { enabled: false, .. }
            ) || matches!(&pending.answer.command,
                Command::SetMetadataProvider { provider, enabled: false }
                    if provider == crate::metadata::AUDIO_DB
            )
        }) {
            return Err(error(ErrorCode::Cancelled));
        }
        let id = self.new_job();
        receipt.job = Some(id);
        let reset = !work.background && matches!(work.action, Action::Ensure | Action::Search(_));
        let task = Arc::new(ArtistTask::new(id, work, &shared));
        self.metadata
            .artist_queue
            .push_back((task.clone(), origin.clone()));
        let status = shared.artist_job_status(&task, None);
        shared.set_artist_job_status(&task.work.input, status.clone(), reset);
        self.emit_artist_status(&task, origin.clone(), &status, None);
        self.emit_as(
            Some(origin),
            Event::JobProgress {
                job: id,
                kind: JobKind::Metadata,
                done: 0,
                total: Some(1),
            },
        );
        if !task.background() {
            self.preempt_background_artist();
        }
        self.run_artist_front();
        Ok(true)
    }

    fn emit_artist_status(
        &mut self,
        task: &ArtistTask,
        origin: Origin,
        status: &MetadataStatus,
        finished: Option<JobId>,
    ) {
        self.emit_as(
            Some(origin),
            Event::MetadataChanged {
                target: task.work.input.target(),
                revision: status.revision.clone(),
                state: status.state,
                job: status.job.or(finished),
                stage: status.stage,
            },
        );
    }

    pub(super) fn preempt_background_artist(&mut self) {
        use std::sync::atomic::Ordering;
        let queue = &self.metadata.artist_queue;
        let foreground = queue
            .iter()
            .find(|(task, _)| !task.background() && task.started.load(Ordering::Acquire))
            .or_else(|| queue.iter().find(|(task, _)| !task.background()))
            .map(|(task, _)| task.id);
        let lyrics = !self.metadata.queue.is_empty();
        for (task, _) in queue {
            let pause = foreground.map_or(lyrics && task.background(), |id| id != task.id);
            task.pause(task.started.load(Ordering::Acquire) && pause);
        }
    }

    pub(super) fn run_artist_front(&mut self) {
        use std::sync::atomic::Ordering;
        self.preempt_background_artist();
        let queue = &self.metadata.artist_queue;
        let foreground = queue.iter().find(|(task, _)| !task.background());
        let next = if foreground.is_some() {
            if queue
                .iter()
                .any(|(task, _)| !task.background() && task.started.load(Ordering::Acquire))
            {
                return;
            }
            foreground
        } else if self.metadata.queue.is_empty()
            && !queue
                .iter()
                .any(|(task, _)| task.started.load(Ordering::Acquire))
        {
            queue.front()
        } else {
            None
        };
        let Some((task, _)) = next else { return };
        task.started.store(true, Ordering::Release);
        if !self
            .metadata
            .artist_worker
            .as_ref()
            .is_some_and(|worker| worker.submit(task.clone()))
        {
            self.artist_metadata_update(Update::Done(
                task.id,
                Box::new(Err(error(ErrorCode::ProviderUnavailable))),
            ));
        }
    }

    pub(super) fn expire_artist_jobs(&mut self) {
        let now = self.metadata.shared.clock.now();
        let mut removed = Vec::new();
        self.metadata.artist_queue.retain(|(task, origin)| {
            if !task.started.load(std::sync::atomic::Ordering::Acquire) && task.queued_until <= now
            {
                removed.push((task.clone(), origin.clone()));
                false
            } else {
                true
            }
        });
        for (task, origin) in removed {
            let code = if task.work.background {
                ErrorCode::Cancelled
            } else {
                ErrorCode::ProviderTimeout
            };
            self.finish_artist_job(&task, origin, Err(error(code)));
        }
        self.run_artist_front();
    }

    pub(super) fn cancel_artist_jobs(&mut self, matches: impl Fn(&ArtistTask) -> bool) -> bool {
        let mut removed = Vec::new();
        self.metadata.artist_queue.retain(|(task, origin)| {
            if matches(task) {
                task.cancel(&self.metadata.shared);
                removed.push((task.clone(), origin.clone()));
                false
            } else {
                true
            }
        });
        let changed = !removed.is_empty();
        for (task, origin) in removed {
            self.finish_artist_job(&task, origin, Err(error(ErrorCode::Cancelled)));
        }
        if changed {
            self.run_artist_front();
        }
        changed
    }

    pub(in crate::actor) fn artist_metadata_update(&mut self, event: Update) {
        if matches!(event, Update::Settings) {
            self.emit_as(None, Event::MetadataSettingsChanged);
            return;
        }
        let id = match &event {
            Update::Progress(id, _)
            | Update::Search(id, _)
            | Update::Solved(id, _)
            | Update::Done(id, _) => *id,
            Update::Settings => return,
        };
        let Some(index) = self
            .metadata
            .artist_queue
            .iter()
            .position(|(task, _)| task.id == id)
        else {
            return;
        };
        let (task, origin) = self.metadata.artist_queue[index].clone();
        let shared = self.metadata.shared.clone();
        match event {
            Update::Search(id, update) if task.id == id => {
                if let Some(status) = shared.artist_search_update(&task, update) {
                    self.emit_artist_status(&task, origin, &status, None);
                }
            }
            Update::Progress(id, stage) if task.id == id => {
                if task.background()
                    && self.metadata.artist_queue.iter().any(|(other, _)| {
                        !other.background()
                            && other.work.input.evidence.key == task.work.input.evidence.key
                    })
                {
                    return;
                }
                let status = shared.artist_job_status(&task, Some(stage));
                shared.set_artist_job_status(&task.work.input, status.clone(), false);
                self.emit_artist_status(&task, origin, &status, None);
            }
            Update::Solved(id, result) if task.id == id => {
                let scheduled = (*result).and_then(|output| {
                    let library = store(self.catalog.as_ref())?;
                    self.metadata
                        .disk
                        .as_ref()
                        .ok_or_else(|| error(ErrorCode::Io))?
                        .finish_artist(shared, library.clone(), task.clone(), output)
                });
                if let Err(error) = scheduled {
                    self.artist_metadata_update(Update::Done(task.id, Box::new(Err(error))));
                }
            }
            Update::Done(id, result) if task.id == id => {
                self.metadata.artist_queue.remove(index);
                self.finish_artist_job(&task, origin, *result);
                self.run_artist_front();
            }
            _ => {}
        }
    }

    fn finish_artist_job(
        &mut self,
        task: &ArtistTask,
        origin: Origin,
        result: Result<(Output, Input), ContractError>,
    ) {
        let shared = self.metadata.shared.clone();
        let mut status = shared.artist_job_status(task, None);
        status.job = None;
        let result = result.and_then(|(output, current)| {
            shared.artist_job_finished(&task.work, current, &mut status, output)
        });
        let (result, blocked) = match store(self.catalog.as_ref()) {
            Ok(library) => shared.account_artist_completion(library, task, result),
            Err(error) => (Err(error), task.work.background),
        };
        let outcome = match result {
            Ok(candidate_count) => JobOutcome::Completed {
                report: JobReport::Metadata {
                    state: status.state,
                    candidate_count,
                },
            },
            Err(e) if e.code == ErrorCode::Cancelled => {
                status.state = MetadataState::Cancelled;
                shared.artist_job_failed(task, status.clone());
                JobOutcome::Cancelled
            }
            Err(error) => {
                status.state = if blocked {
                    MetadataState::Blocked
                } else {
                    MetadataState::Failed
                };
                if error.details.provider.is_some() {
                    status.provider.clone_from(&error.details.provider);
                }
                status.retry_at_ms = error.details.retry_at_ms;
                status.error = Some(error.clone());
                shared.artist_job_failed(task, status.clone());
                JobOutcome::Failed { error }
            }
        };
        self.emit_artist_status(task, origin.clone(), &status, Some(task.id));
        if matches!(outcome, JobOutcome::Completed { .. }) {
            self.emit_as(
                Some(origin.clone()),
                Event::JobProgress {
                    job: task.id,
                    kind: JobKind::Metadata,
                    done: 1,
                    total: Some(1),
                },
            );
        }
        self.emit_as(
            Some(origin),
            Event::JobFinished {
                job: task.id,
                kind: JobKind::Metadata,
                outcome,
            },
        );
    }
}
