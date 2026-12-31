use super::*;

impl<D: Document> Store<D> {
    pub fn without_signing(mut self) -> Self {
        self.keys = None;
        self
    }

    pub fn add(&mut self, statements: &str) -> Result<usize, String> {
        self.append(&[statements], |_| Ok(()), |_| (), |_, _| ()).map(|(count, ())| count)
    }

    pub fn add_if(&mut self, statements: &str, check: impl FnOnce(&D) -> Result<(), String>) -> Result<usize, String> {
        self.append(
            &[statements],
            |state| {
                state.document.settle();
                check(&state.document)
            },
            |_| (),
            |_, _| (),
        )
        .map(|(count, ())| count)
    }

    pub fn add_at(&mut self, statements: &str, revision: &str) -> Result<String, String> {
        self.append_at(&[statements], revision, |_| (), |_, _| ()).map(|(next, ())| next)
    }

    pub fn add_at_with<R>(
        &mut self,
        statements: &str,
        revision: &str,
        project: impl FnOnce(&D) -> R,
    ) -> Result<(String, R), String> {
        self.add_parts_at_with(&[statements], revision, project)
    }

    pub fn add_parts_at_with<R>(
        &mut self,
        parts: &[&str],
        revision: &str,
        project: impl FnOnce(&D) -> R,
    ) -> Result<(String, R), String> {
        self.add_parts_observed(parts, revision, |_| (), |document, _| project(document))
    }

    pub fn add_parts_observed<T, R>(
        &mut self,
        parts: &[&str],
        revision: &str,
        sample: impl Fn(&D) -> T,
        project: impl FnOnce(&D, &[T]) -> R,
    ) -> Result<(String, R), String> {
        self.append_at(parts, revision, sample, |document, samples| {
            document.settle();
            project(document, samples)
        })
    }

    fn append_at<T, R>(
        &mut self,
        parts: &[&str],
        revision: &str,
        sample: impl Fn(&D) -> T,
        project: impl FnOnce(&mut D, &[T]) -> R,
    ) -> Result<(String, R), String> {
        let (_, receipt) = self.append(
            parts,
            |state| {
                if state.read.start() != revision {
                    return Err("ledger_changed: refresh before submitting another batch".into());
                }
                Ok(())
            },
            sample,
            project,
        )?;
        self.state
            .as_ref()
            .map(|state| (state.read.start(), receipt))
            .ok_or_else(|| "written but revision uncertain: refresh and reconcile".into())
    }

    fn append<T, R>(
        &mut self,
        parts: &[&str],
        check: impl FnOnce(&mut State<D>) -> Result<(), String>,
        sample: impl Fn(&D) -> T,
        project: impl FnOnce(&mut D, &[T]) -> R,
    ) -> Result<(usize, R), String> {
        let capacity =
            parts.iter().fold(0usize, |n, part| (n + part.len() + usize::from(!part.ends_with('\n'))).min(1 << 20));
        let mut statements = parts
            .iter()
            .enumerate()
            .flat_map(|(i, part)| part.lines().map(move |line| (i, line)))
            .filter(|(_, line)| !line.trim().is_empty())
            .peekable();
        if statements.peek().is_none() {
            return Err("there is nothing to add".into());
        }
        let file = self.file.clone();
        let label = if self.guard.is_some() { "log" } else { file.as_str() };
        let failed = |e: Error| format!("{label}: {e}");
        mark!("start");
        let mut open = match &self.held {
            Some(Held { file, lost: None }) if is_at(file, &self.file) => file.try_clone().map_err(failed)?,
            Some(_) => return Err(format!("{label}: the lines before have to be synced first; nothing was added")),
            None => {
                let open = OpenOptions::new()
                    .read(true)
                    .append(true)
                    .create(self.guard.is_none())
                    .open(&self.file)
                    .map_err(failed)?;
                open.lock().map_err(failed)?;
                open
            }
        };
        mark!("locked");
        self.check_file(&open)?;
        let mut state = self.refresh()?;
        if self.keys.is_none() && state.read.keys.has_admin() {
            self.state = Some(state);
            return Err(sign::HOLD.into());
        }
        if let Err(error) = check(&mut state) {
            self.state = Some(state);
            return Err(error);
        }
        mark!("refreshed");
        let (before, hash, start) = (state.read.length, state.read.hash.clone(), Instant::now());
        let mut private = Vec::new();
        let text = std::mem::replace(state.document.text(), Text::Memory(String::new()));
        *state.document.text() = Text::Supposed(Box::new(text), before, String::with_capacity(capacity));
        let mut count = 0;
        let added = (|| {
            let mut batch = sign::Batch::new(self.keys.as_deref());
            let mut samples = Vec::with_capacity(parts.len() + 1);
            while let Some((i, statement)) = statements.next() {
                while samples.len() <= i {
                    samples.push(sample(&state.document));
                }
                let added = Private::seal(statement).and_then(|(statement, text)| {
                    private.extend(text);
                    state.add(&mut batch, &statement, count == 0)
                });
                added.map_err(|error| (count, error))?;
                count += 1;
                if count == 1 {
                    state.document.prepare_append(statements.clone().map(|(_, line)| line));
                }
            }
            while samples.len() <= parts.len() {
                samples.push(sample(&state.document));
            }
            mark!("applied");
            Ok(project(&mut state.document, &samples))
        })();
        let text = std::mem::replace(state.document.text(), Text::Memory(String::new()));
        let Text::Supposed(text, _, more) = text else { unreachable!("it was put there") };
        *state.document.text() = *text;
        let receipt = match added {
            Ok(value) => value,
            Err((number, error)) => {
                if number == 0 && state.read.length == before {
                    self.state = Some(state);
                    return Err(error);
                }
                self.restore(state, hash, before, more);
                return Err(format!("statement {}: {error}; nothing was added", number + 1));
            }
        };
        mark!("projected");
        let written = (|| {
            self.check_file(&open)?;
            if open.metadata().map_err(failed)?.len() > before {
                crate::warn("last_line_taken_out", label, 1);
                open.set_len(before).map_err(failed)?;
            }
            if let Err(error) = open.write_all(more.as_bytes()) {
                open.set_len(before).map_err(failed)?;
                return Err(failed(error));
            }
            if let Err(error) = self.private().add(&private) {
                open.set_len(before).map_err(failed)?;
                return Err(format!("{label}.private: {error}; nothing was added"));
            }
            #[cfg(test)]
            let about = crate::tests::fault("fstat").and_then(|()| open.metadata());
            #[cfg(not(test))]
            let about = open.metadata();
            about.map_err(|error| self.take_back(&open, before, &private, failed(error)))
        })();
        let about = match written {
            Ok(about) => about,
            Err(error) => {
                self.restore(state, hash, before, more);
                return Err(error);
            }
        };
        mark!("written");
        state.stamp = stamp(&about);
        let publish = state.read.lines >= self.saved + publish_interval(self.saved) || self.is_slow(start);
        // A snapshot has only lines that are on the disk.
        let holds = self.holds && !publish;
        if self.sync
            && !holds
            && let Err(error) = on_disk(&open)
        {
            // The lines are in the file, so the document that has them stays.
            self.state = Some(state);
            if let Some(held) = &mut self.held {
                held.lost = Some(error.clone());
            }
            return Err(error);
        }
        mark!("synced");
        if publish && let Err(error) = self.save(true, &mut state) {
            let error = self.take_back(&open, before, &private, error);
            if let Some(folder) = &self.cache {
                snapshot::discard::<D>(folder, &self.file);
            }
            self.restore(state, hash, before, more);
            return Err(error);
        }
        self.state = Some(state).filter(|state| state.read.length == about.len());
        self.added = self.state.as_ref().map(|state| state.stamp);
        if holds {
            self.held.get_or_insert(Held { file: open, lost: None });
        } else {
            self.vouch_added();
            // Its sync was one of the whole file.
            self.held = None;
            if !self.sync {
                crate::keep_later(open);
            }
        }
        mark!("done");
        Ok((count, receipt))
    }

    pub(super) fn vouch_added(&mut self) {
        let threshold = self.publication_threshold();
        if self.start.as_ref().is_some_and(|start| start.length >= threshold)
            && self.cache.is_some()
            && let Some(stamp) = self.added.take()
        {
            self.vouch(stamp);
        }
    }

    /// Takes lines out again that were written whole, before the lock lets anybody see them.
    fn take_back(&mut self, open: &File, before: u64, private: &[String], error: String) -> String {
        let mut cut = open.set_len(before).map_err(|e| e.to_string());
        if self.sync && cut.is_ok() {
            cut = on_disk(open);
            if let (Some(held), Err(error)) = (&mut self.held, &cut) {
                held.lost = Some(error.clone());
            }
        }
        match cut.and_then(|()| self.private().take_back(private).map_err(|e| e.to_string())) {
            Ok(()) => format!("{error}; nothing was added"),
            Err(more) => format!("{error}; and what was written could not be taken back: {more}"),
        }
    }

    /// After an append that failed: `failed` has lines that the file has not, so the document is made
    /// anew from the file, and takes what else `failed` kept through [`Document::resume_from`].
    fn restore(&mut self, failed: State<D>, hash: Sha256, before: u64, more: String) {
        self.reopen();
        (self.retained_stamp, self.added) = (None, None);
        self.keep(failed.document, hash, before, more);
        // If this fails too, `failed` is kept until the file can be read. If it has other lines by
        // then, nobody can tell what a reader of `failed` was told, so it is dropped.
        if let Ok(state) = self.refresh() {
            self.state = Some(state);
        }
    }
}

impl<D: Document> State<D> {
    fn add(&mut self, keys: &mut sign::Batch, statement: &str, first: bool) -> Result<(), String> {
        if statement.contains('\r') {
            return Err("one statement is one line".into());
        }
        if sign::split(statement).1.is_some() {
            return Err("leave the signature out; it is made here".into());
        }
        if (first || !D::VALIDATES_ON_ADD || self.read.keys.has_admin()) && !sign::is_key(statement) {
            self.document.check(statement)?;
        }
        let line = self.read.keys.sign(keys, statement, |s| self.document.signer(s), &self.read.hash)?;
        if let Text::Supposed(.., more) = self.document.text() {
            more.push_str(&line);
            more.push('\n');
        }
        self.read.add(&mut self.document, self.read.length, &line)?;
        fits::<D>(&line)
    }
}
