//! The worker's half of listening: the watch that offers only hosts that became available after
//! it began. With a viewer that can browse it is a second watch on a connection of its own,
//! beside the browse watch that feeds the network list. An installed viewer from before browse
//! mode has one plain watch for both; turning listening on then replaces it with a fresh one,
//! so that what is new counts from that moment.
use super::*;
use rdx_control::client_owner::wire::AttemptDetail;

pub(super) struct ListenWatch {
    /// The turn of listening this watch serves, named in everything reported about it.
    run: u64,
    /// The watch's own connection. None when the one plain watch in `Owner::source` serves
    /// listening as well.
    pub(super) own: Option<InstalledDiscovery>,
    /// What the interface last heard of this watch, so only a change is sent.
    published: Option<(Vec<NearbyRow>, bool)>,
    /// Listening was turned off while a viewer ran on this watch's connection, which is needed
    /// back to confirm the viewer's cleanup.
    is_ending: bool,
}

impl ListenWatch {
    /// A watch over a connection a test holds the other end of, or with None the one that
    /// shares the network list's plain watch.
    #[cfg(all(test, target_os = "macos"))]
    pub(super) fn for_test(run: u64, own: Option<InstalledDiscovery>) -> Self {
        Self {
            run,
            own,
            published: None,
            is_ending: false,
        }
    }
}

/// Which watches stopped answering while a blocking step kept them renewed.
#[derive(Clone, Copy, Default)]
pub(super) struct Lost {
    is_source_lost: bool,
    is_listen_lost: bool,
}

/// Renews every watch while a step that can block waits; the owner closes a watch that goes
/// unpolled for its five second lease.
pub(super) struct KeepAlive<'a> {
    source: Option<&'a mut InstalledDiscovery>,
    listen: Option<&'a mut InstalledDiscovery>,
    lost: Lost,
}

impl KeepAlive<'_> {
    pub(super) fn renew(&mut self) {
        renew(self.source.as_deref_mut(), &mut self.lost.is_source_lost);
        renew(self.listen.as_deref_mut(), &mut self.lost.is_listen_lost);
    }

    pub(super) fn lost(self) -> Lost {
        self.lost
    }
}

fn renew(watch: Option<&mut InstalledDiscovery>, is_lost: &mut bool) {
    if let Some(watch) = watch.filter(|_| !*is_lost) {
        *is_lost = watch.poll().is_err();
    }
}

impl Owner {
    pub(super) fn keep_alive(&mut self) -> KeepAlive<'_> {
        KeepAlive {
            source: self.source.as_mut(),
            listen: self.listen.as_mut().and_then(|watch| watch.own.as_mut()),
            lost: Lost::default(),
        }
    }

    pub(super) fn drop_lost(&mut self, lost: Lost) {
        if lost.is_source_lost {
            self.discovery_unavailable(LAN_STOPPED);
        }
        if lost.is_listen_lost {
            self.drop_listen();
        }
    }

    pub(super) fn has_own_listen_watch(&self) -> bool {
        self.listen
            .as_ref()
            .is_some_and(|watch| watch.own.is_some())
    }

    /// Where the device list can ask the viewer owner: whichever watch is up. While the owner
    /// runs it holds the pairing store, so the list must not open the store itself.
    pub(super) fn refresh_listing(&mut self) {
        let own = self.listen.as_ref().and_then(|watch| watch.own.as_ref());
        let endpoint = self.source.as_ref().or(own);
        self.listing.set(endpoint.map(InstalledDiscovery::endpoint));
    }

    /// `SessionCommand::Listen`: answers with `Msg::ListenWatch`, then reports the watch.
    pub(super) fn start_listening(&mut self, run: u64) {
        let result = self.rewatch(run).map_err(|error| error.to_string());
        let is_ready = result.is_ok();
        self.send(Msg::ListenWatch { run, result });
        if is_ready {
            self.poll_sources();
        }
    }

    fn rewatch(&mut self, run: u64) -> io::Result<()> {
        if let Some(text) = self.refusal() {
            return Err(invalid(&text));
        }
        // An earlier turn's watch counted from an earlier moment.
        self.listen = None;
        let own = if self.source.is_some() {
            self.watch_beside_source()?
        } else {
            self.start_and_watch()?
        };
        self.listen = Some(ListenWatch {
            run,
            own,
            published: None,
            is_ending: false,
        });
        // The list's watch may have been lost meanwhile; the owner still runs for this one,
        // so the device list must go on asking it and not open the pairing store itself.
        self.refresh_listing();
        Ok(())
    }

    /// The listening watch next to a network list that is running: a connection of its own,
    /// or None when the one plain watch serves both. A viewer owner that is no longer where
    /// the list found it is started again, once, and the list's watch is replaced only when
    /// that works. An owner that answers and refuses would refuse again, so that is final.
    /// The list's watch can be lost while this one starts: the new watch is then listening's
    /// own, and the list is started again as after any other loss, so that a viewer that can
    /// browse is not left with a list of only the hosts that are new from now.
    fn watch_beside_source(&mut self) -> io::Result<Option<InstalledDiscovery>> {
        let (connection, has_steps) = match self.connect_beside() {
            Err(error) if error.kind() != io::ErrorKind::Interrupted => {
                return self.start_and_watch();
            }
            connected => connected?,
        };
        let fresh = self.watch_on(connection, has_steps)?;
        let is_list_plain = self.source.as_ref().is_some_and(|s| !s.is_browse());
        if !is_list_plain {
            return Ok(Some(fresh));
        }
        // The one plain watch is replaced, so that what is new counts from now.
        self.install_source(fresh);
        Ok(None)
    }

    /// Starts the viewer and the network list's watch, then the listening watch beside it.
    fn start_and_watch(&mut self) -> io::Result<Option<InstalledDiscovery>> {
        self.start_for_listening()?;
        if self.source.as_ref().is_some_and(|s| s.is_browse()) {
            let (connection, has_steps) = self.connect_beside()?;
            return self.watch_on(connection, has_steps).map(Some);
        }
        // The plain watch started a moment ago already counts from now.
        Ok(None)
    }

    /// Listening may download and install the viewer the first time, as `rdx join --listen`
    /// does.
    fn start_for_listening(&mut self) -> io::Result<()> {
        let bundle = self.ensure_viewer()?;
        let started = self.start_source(&bundle)?;
        self.install_started(started);
        Ok(())
    }

    /// A second connection to the owner that runs the network list, and whether that owner
    /// took the list's request for steps: both are read from the list's watch before this
    /// waits, because the watch can be lost and replaced meanwhile. The list's watch is
    /// renewed while this waits, and is left as it was when this fails.
    fn connect_beside(&mut self) -> io::Result<(Connection, bool)> {
        let source = self.source.as_ref();
        let (endpoint, has_steps) = source
            .map(|source| (source.endpoint(), source.has_steps()))
            .ok_or_else(|| invalid("Viewer discovery is unavailable."))?;
        let connection = self.guarded(|check| endpoint.connect(&mut || check()))?;
        Ok((connection, has_steps))
    }

    /// A plain watch on `connection`, which counts what is new from now. The joins that
    /// listening opens run on it, so it asks for their steps when the owner is known to
    /// report them.
    fn watch_on(
        &mut self,
        connection: Connection,
        has_steps: bool,
    ) -> io::Result<InstalledDiscovery> {
        let detail = has_steps.then_some(AttemptDetail::Steps);
        self.guarded(|check| InstalledDiscovery::watch_on(connection, detail, &mut || check()))
    }

    /// `SessionCommand::StopListening`. A watch whose connection a viewer runs on is dropped
    /// once the viewer has handed it back.
    pub(super) fn stop_listening(&mut self) {
        let is_lent = self.viewer.is_some() && self.is_viewer_on_listen;
        match &mut self.listen {
            Some(watch) if is_lent => watch.is_ending = true,
            _ => self.listen = None,
        }
        self.refresh_listing();
    }

    /// The listening watch's connection is back from a viewer.
    pub(super) fn end_listen_session(&mut self) {
        if self.listen.as_ref().is_some_and(|watch| watch.is_ending) {
            self.listen = None;
            self.refresh_listing();
        }
    }

    /// The listening watch is gone, and the interface is told so it can ask for another.
    pub(super) fn drop_listen(&mut self) {
        if let Some(watch) = self.listen.take() {
            self.send(Msg::ListenLost { run: watch.run });
        }
        self.refresh_listing();
    }

    /// The network list's watch is gone; listening goes with it when it read the same one.
    pub(super) fn drop_shared_listen(&mut self) {
        if self
            .listen
            .as_ref()
            .is_some_and(|watch| watch.own.is_none())
        {
            self.drop_listen();
        }
    }

    /// The watch listening reads, unless a viewer runs on its connection.
    fn free_listen_source(&mut self) -> Option<&mut InstalledDiscovery> {
        let is_viewer_open = self.viewer.is_some();
        if !self.has_own_listen_watch() {
            let is_listening = self.listen.is_some();
            return self
                .source
                .as_mut()
                .filter(|_| is_listening && !is_viewer_open);
        }
        let is_lent = is_viewer_open && self.is_viewer_on_listen;
        let own = self.listen.as_mut()?.own.as_mut();
        own.filter(|_| !is_lent)
    }

    /// `SessionCommand::Dismiss`: the owner then keeps that hosting run out of this watch.
    pub(super) fn dismiss(&mut self, selection: SelectionId) {
        let Some(source) = self.free_listen_source() else {
            return;
        };
        if source.dismiss(selection).is_err() {
            return self.lose_listen_source();
        }
        self.forget_listen_report();
    }

    fn lose_listen_source(&mut self) {
        if self.has_own_listen_watch() {
            self.drop_listen();
        } else {
            self.discovery_unavailable(LAN_STOPPED);
        }
    }

    /// The next poll reports the watch again, whether or not it changed.
    pub(super) fn forget_listen_report(&mut self) {
        if let Some(watch) = &mut self.listen {
            watch.published = None;
        }
    }

    /// Polls every watch whose connection no viewer runs on.
    pub(super) fn poll_sources(&mut self) {
        let is_viewer_open = self.viewer.is_some();
        if !is_viewer_open || self.is_viewer_on_listen {
            self.poll_idle_source();
        }
        if !is_viewer_open || !self.is_viewer_on_listen {
            self.poll_listen();
        }
    }

    fn poll_listen(&mut self) {
        let own = self.listen.as_mut().and_then(|watch| watch.own.as_mut());
        let Some(source) = own else {
            return;
        };
        let Ok((rows, is_partial)) = source.poll() else {
            return self.drop_listen();
        };
        // After a session the rows are unknown until the owner answers again.
        if !source.has_current_snapshot() {
            return;
        }
        let rows = rows
            .iter()
            .take(MAX_NEARBY)
            .filter_map(NearbyRow::from_wire)
            .collect();
        self.publish_listen(rows, is_partial);
    }

    /// The network list's rows are also what listening reads when both use one watch.
    pub(super) fn publish_shared_listen(&mut self, rows: &[NearbyRow], is_partial: bool) {
        if self
            .listen
            .as_ref()
            .is_some_and(|watch| watch.own.is_none())
        {
            self.publish_listen(rows.to_vec(), is_partial);
        }
    }

    fn publish_listen(&mut self, rows: Vec<NearbyRow>, is_partial: bool) {
        let Some(watch) = &mut self.listen else {
            return;
        };
        let report = (rows, is_partial);
        if watch.published.as_ref() == Some(&report) {
            return;
        }
        watch.published = Some(report.clone());
        let (run, (rows, is_partial)) = (watch.run, report);
        self.send(Msg::ListenLan {
            run,
            rows,
            is_partial,
        });
    }
}
