use super::*;

impl<D: Document> Store<D> {
    pub fn read(&mut self) -> Result<&D, String> {
        Ok(&self.read_state()?.document)
    }

    pub fn read_versioned(&mut self) -> Result<(&D, String), String> {
        let state = self.read_state()?;
        Ok((&state.document, state.read.start()))
    }

    pub fn retained(&mut self, revision: &str) -> Result<Option<&D>, String> {
        let Some(state) = self.state.as_ref() else { return Ok(None) };
        if state.read.start() != revision {
            return Ok(None);
        }
        let failed = |e: Error| format!("{}: {e}", self.label());
        let shared = File::open(&self.file).map_err(failed)?;
        if self.held.is_none() {
            shared.lock_shared().map_err(failed)?;
        }
        self.check_file(&shared)?;
        let current = stamp(&shared.metadata().map_err(failed)?);
        if current != state.stamp && self.retained_stamp != Some(current) {
            let text = Text::File(self.open_read()?);
            if !self.matches_prefix(&text, current, false).map_err(|e| format!("{}: {e}", self.label()))? {
                return Ok(None);
            }
            *self.state.as_mut().expect("retained state").document.text() = text;
            self.retained_stamp = Some(current);
        }
        let state = self.state.as_mut().expect("retained state");
        state.document.settle();
        Ok(Some(&state.document))
    }

    fn read_state(&mut self) -> Result<&State<D>, String> {
        let failed = |e: Error| format!("{}: {e}", self.label());
        mark!("reading");
        let shared = File::open(&self.file).map_err(failed)?;
        if self.held.is_none() {
            shared.lock_shared().map_err(failed)?;
        }
        self.check_file(&shared)?;
        mark!("read-locked");
        let state = if let Some(state) = &self.state
            && state.stamp
                == if self.guard.is_some() { stamp(&shared.metadata().map_err(failed)?) } else { self.stamp()? }
        {
            self.retained_stamp = None;
            self.state.as_mut().unwrap()
        } else {
            let current = self.refresh()?;
            self.state.insert(current)
        };
        state.document.settle();
        Ok(state)
    }

    pub fn ready<'a>(&mut self, questions: impl IntoIterator<Item = &'a str>) -> Result<&D, String> {
        Ok(&self.prepare_state(questions)?.document)
    }

    pub fn ready_versioned<'a>(
        &mut self,
        questions: impl IntoIterator<Item = &'a str>,
    ) -> Result<(&D, String), String> {
        let state = self.prepare_state(questions)?;
        Ok((&state.document, state.read.start()))
    }

    fn prepare_state<'a>(&mut self, questions: impl IntoIterator<Item = &'a str>) -> Result<&State<D>, String> {
        self.read()?;
        let mut state = self.state.take().expect("it was read");
        let mut done = 0;
        for question in questions {
            done += state.document.prepare(question)?;
        }
        if done >= SAVED {
            state = self.publish(state)?;
        }
        Ok(self.state.insert(state))
    }

    pub fn suppose(&mut self, question: &str, statements: &str) -> Result<D, String> {
        self.ready([question])?;
        let State { mut document, read, .. } = self.state.take().expect("it was read");
        let lines = || statements.lines().map(str::trim).filter(|line| !line.is_empty());
        let sealed = lines().map(|line| Ok(Private::seal(line)?.0)).collect::<Result<Vec<_>, String>>()?;
        let more: String = sealed.iter().map(|line| format!("{line}\n")).collect();
        let before = std::mem::replace(document.text(), Text::Memory(String::new()));
        *document.text() = Text::Supposed(Box::new(before), read.length, more);
        let mut at = read.length;
        for (number, line) in sealed.iter().enumerate() {
            document
                .check(line)
                .and_then(|()| document.add(at, line))
                .and_then(|()| fits::<D>(line))
                .map_err(|e| format!("statement {}: {e}", number + 1))?;
            at += line.len() as u64 + 1;
        }
        document.settle();
        document.prepare(question)?;
        Ok(document)
    }

    pub(super) fn refresh(&mut self) -> Result<State<D>, String> {
        let mut state = self.follow()?;
        if let Some(mut kept) = self.kept.take()
            && state.read.hash.clone().finalize() == kept.hash.finalize()
        {
            state.document.settle();
            state.document.resume_from(&mut kept.document);
        }
        Ok(state)
    }

    /// Keeps `document` until the file is read again. Its lines after `end` are not in the file.
    pub(super) fn keep(&mut self, mut document: D, hash: Sha256, end: u64, more: String) {
        let text = std::mem::replace(document.text(), Text::Memory(String::new()));
        *document.text() = Text::Supposed(Box::new(text), end, more);
        self.kept = Some(Box::new(Kept { document, hash }));
    }

    fn follow(&mut self) -> Result<State<D>, String> {
        let verified = self.retained_stamp.take().filter(|_| self.state.is_some());
        let file = self.file.clone();
        let label = if self.guard.is_some() { "log" } else { file.as_str() };
        let failed = |e: Error| format!("{label}: {e}");
        let open = self.open_read()?;
        let stamp = stamp(&open.metadata().map_err(failed)?);
        let mut alone = None;
        let warm = self.batch_snapshots && self.state.is_some();
        let guarded = self.guard.is_some();
        let snapshot = |folder: &std::path::Path, source: &File| {
            if guarded {
                snapshot::open_with::<D>(folder, &file, || source.try_clone())
            } else {
                snapshot::open::<D>(folder, &file)
            }
        };
        if self.state.is_none()
            && let Some(folder) = &self.cache
        {
            self.writer_start = None;
            self.state = snapshot(folder, &open).ok();
            if self.state.is_none() && stamp.0 > LONG {
                alone = snapshot::alone(folder, &file).ok();
                self.state = snapshot(folder, &open).ok();
            }
            if let Some(State { read, .. }) = &self.state {
                (self.saved, self.named) = (read.lines, read.lines);
                drop(alone.take());
                self.start = Some(read.checkpoint());
            }
        }
        if let Some(state) = self.state.take_if(|state| state.stamp == stamp) {
            return Ok(state);
        }
        let reader = Text::File(open.try_clone().map_err(failed)?);
        let text = Text::File(open);
        let valid = verified == Some(stamp) || self.matches_prefix(&text, stamp, true).map_err(failed)?;
        let mut state = match self.state.take() {
            Some(mut state) if valid => {
                let threshold = if shared_interval(self.named, warm) == SAVED { LONG / 2 } else { LONG };
                if warm
                    && stamp.0.saturating_sub(state.read.length) >= threshold
                    && let Some(folder) = &self.cache
                {
                    let current = || {
                        let Text::File(source) = &text else { unreachable!() };
                        snapshot(folder, source)
                            .ok()
                            .filter(|p| p.stamp == stamp && p.read.length == stamp.0 && p.read.lines > state.read.lines)
                    };
                    let peer = current().or_else(|| {
                        alone = snapshot::lead_refresh(folder, &file).ok()?;
                        current()
                    });
                    if let Some(mut peer) = peer {
                        drop(alone.take());
                        if peer.document.resume_from(&mut state.document) {
                            self.saved = peer.read.lines;
                            self.named = peer.read.lines;
                            self.writer_start = None;
                            self.start = Some(peer.read.checkpoint());
                            return Ok(peer);
                        }
                    }
                }
                *state.document.text() = text;
                State { stamp, ..state }
            }
            before => {
                if before.is_some() {
                    // It doesn't go on from what was here before: somebody changed or cut it.
                    crate::warn("rewritten", label, 1);
                }
                self.writer_start = None;
                (self.saved, self.named, self.start) = (0, 0, None);
                State { document: D::new(text), stamp, read: Read::default(), saved: None }
            }
        };
        let start = Instant::now();
        let (mut errors, mut wrong, mut checks) = (Vec::new(), 0, Vec::new());
        let interval = shared_interval(self.named, warm);
        let read = reader.raw_lines(state.read.length..stamp.0, |at, raw| {
            match state.read.add(&mut state.document, at, raw) {
                Ok(check) => checks.extend(check),
                Err(error) => {
                    wrong += 1;
                    if wrong <= WRONG {
                        errors.push(format!("line {}: {error}", state.read.lines));
                    }
                }
            }
            if checks.len() == CHECKS {
                errors.extend(sign::verify(&checks).err());
                checks.clear();
            }
            let replay = replay_interval(self.saved, stamp.0).max(interval);
            let publishing = warm && state.read.lines.saturating_sub(self.named) >= interval;
            if state.read.lines >= self.saved + replay
                && (!publishing || stamp.0.saturating_sub(state.read.length) > 4096)
            {
                errors.extend(self.save(false, &mut state).err());
            }
        });
        errors.extend(sign::verify(&checks).err());
        if let Err(error) = read {
            if errors.is_empty() {
                // What it has read are whole lines of the file, so the next call goes on after them.
                // No file has this stamp, so that call does read on.
                state.stamp = (state.read.length, SystemTime::UNIX_EPOCH);
                self.state = Some(state);
            }
            return Err(failed(error));
        }
        if state.read.length < stamp.0 {
            crate::warn("last_line_not_counted", label, 1);
        }
        if wrong > WRONG {
            errors.push(format!("and {} more", wrong - WRONG));
        }
        if !errors.is_empty() {
            return Err(errors.join("\n"));
        }
        let is_slow = state.read.lines > self.named && self.is_slow(start);
        let is_due = state.read.lines.saturating_sub(self.named) >= interval || is_slow;
        if is_due { self.publish(state) } else { Ok(state) }
    }

    fn publish(&mut self, mut state: State<D>) -> Result<State<D>, String> {
        let Err(error) = self.save(true, &mut state) else { return Ok(state) };
        // Some of its parts may be gone. One kept from before has more to say than this.
        let kept = self.kept.take();
        self.reopen();
        self.kept = kept;
        if self.kept.is_none() {
            let State { document, read, .. } = state;
            self.keep(document, read.hash, read.length, String::new());
        }
        Err(error)
    }

    pub(super) fn matches_prefix(
        &mut self,
        text: &Text,
        stamp: (u64, SystemTime),
        publish: bool,
    ) -> Result<bool, Error> {
        let Some(State { read, .. }) = &self.state else { return Ok(false) };
        let mut guard = None;
        if let (Some(folder), Some(start)) = (&self.cache, &self.start)
            && start.length <= read.length
            && stamp.0 >= read.length
        {
            let revision = start.revision();
            let vouched = || {
                let attests = snapshot::attests::<D>(folder, &self.file, stamp);
                if attests(&revision) {
                    Some(start)
                } else {
                    self.writer_start.as_deref().filter(|old| old.length < start.length && attests(&old.revision()))
                }
            };
            let mut shared = vouched();
            if shared.is_none() && publish && start.length >= LIVE_PREFIX {
                guard = snapshot::verify_prefix(folder, &self.file).ok();
                shared = guard.as_ref().and_then(|_| vouched());
            }
            if let Some(start) = shared {
                drop(guard);
                return Ok(text.hash(start.hash.clone(), start.length, read.length)? == read.hash.clone().finalize());
            }
        }
        #[cfg(test)]
        crate::tests::FULL_CHECKS.set(crate::tests::FULL_CHECKS.get() + 1);
        let still = text.hash(Sha256::new(), 0, read.length)? == read.hash.clone().finalize();
        if still && publish {
            self.vouch(stamp);
        }
        Ok(still)
    }

    pub(super) fn vouch(&mut self, stamp: (u64, SystemTime)) {
        if let (Some(folder), Some(start)) = (&self.cache, &mut self.start) {
            snapshot::vouch::<D>(folder, &self.file, stamp, &start.revision(), &mut start.slot);
        }
    }

    pub(super) fn save(&mut self, for_others: bool, state: &mut State<D>) -> Result<(), String> {
        self.saved = state.read.lines;
        let parts = state.document.parts();
        if parts.is_empty() {
            return Ok(());
        }
        let Some(folder) = &self.cache else { return Ok(()) };
        if !for_others && !spill(&parts) {
            return Ok(());
        }
        let initial = for_others && self.named == 0;
        if for_others {
            state.document.settle();
            self.named = state.read.lines;
            if let Some(mut old) = self.start.take()
                && old.length >= self.publication_threshold()
                && old.length < state.read.length
                && snapshot::attests::<D>(folder, &self.file, state.stamp)(&old.revision())
            {
                old.slot = None;
                self.writer_start = Some(Box::new(old));
            }
            self.start = Some(state.read.checkpoint());
        }
        let name = for_others.then_some(self.file.as_str());
        snapshot::save(folder, name, state, initial).map_err(|e| {
            if self.guard.is_some() { format!("cache: {e}") } else { format!("{}: {e}", folder.display()) }
        })
    }
}
