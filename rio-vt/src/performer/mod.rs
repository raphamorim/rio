pub mod handler;
mod osc;
pub mod parser;

#[cfg(all(test, feature = "pty"))]
mod tests;

#[cfg(feature = "pty")]
use crate::crosswords::Crosswords;
#[cfg(feature = "pty")]
use crate::event::sync::FairMutex;
#[cfg(feature = "pty")]
use crate::event::RioEvent;
#[cfg(feature = "pty")]
use crate::event::{EventListener, Msg, WindowId};
#[cfg(feature = "pty")]
use crate::tmux::session::ControlSession;
#[cfg(feature = "pty")]
use corcovado::channel;
#[cfg(all(unix, feature = "pty"))]
use corcovado::unix::UnixReady;
#[cfg(feature = "pty")]
use corcovado::{self, Events, PollOpt, Ready};
#[cfg(feature = "pty")]
use std::borrow::Cow;
#[cfg(feature = "pty")]
use std::collections::VecDeque;
#[cfg(feature = "pty")]
use std::io::{self, ErrorKind, Read, Write};
#[cfg(feature = "pty")]
use std::sync::Arc;
#[cfg(feature = "pty")]
use std::thread::{Builder, JoinHandle};
#[cfg(feature = "pty")]
use std::time::Instant;
#[cfg(feature = "pty")]
use tracing::error;

/// Like `thread::spawn`, but with a `name` argument.
#[cfg(feature = "pty")]
pub fn spawn_named<F, T, S>(name: S, f: F) -> JoinHandle<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
    S: Into<String>,
{
    Builder::new()
        .name(name.into())
        .spawn(f)
        .expect("thread spawn works")
}

#[cfg(feature = "pty")]
const READ_BUFFER_SIZE: usize = 0x10_0000;
/// Max bytes per read(2). Draining the whole tty queue in one giant
/// read and then parking in poll serializes against the writer;
/// reading in bounded chunks, with a parse between chunks, keeps the
/// queue non-empty so the slave's writer and this reader stream
/// concurrently. (The queue itself is sized by the pty's baud rate;
/// see `create_termp`.)
#[cfg(feature = "pty")]
const READ_CHUNK: usize = 65536;
/// Max bytes to parse per terminal lease. The lease spans the whole
/// `pty_read` call, so this bounds how long the renderer can wait for
/// its snapshot (~1ms of parsing at full SGR density, well inside a
/// 120Hz frame budget); measured ~3% more drain throughput than
/// yielding per chunk.
#[cfg(feature = "pty")]
const MAX_LOCKED_READ: usize = READ_CHUNK * 4;

#[cfg(feature = "pty")]
#[derive(Debug, PartialEq, Eq)]
enum ReadOutcome {
    Idle,
    Closed,
    Budget,
}

#[cfg(feature = "pty")]
enum ExitReason {
    Shutdown,
    ChildExited(Option<i32>),
}

// Guards the pairing that once regressed: a MAX_LOCKED_READ below
// READ_CHUNK ends the burst loop after a single partial chunk.
#[cfg(feature = "pty")]
const _: () = {
    assert!(MAX_LOCKED_READ >= READ_CHUNK);
    assert!(MAX_LOCKED_READ.is_multiple_of(READ_CHUNK));
    assert!(READ_BUFFER_SIZE >= MAX_LOCKED_READ);
};

#[cfg(feature = "pty")]
struct PeekableReceiver<T> {
    rx: channel::Receiver<T>,
    peeked: Option<T>,
}

#[cfg(feature = "pty")]
impl<T> PeekableReceiver<T> {
    fn new(rx: channel::Receiver<T>) -> Self {
        Self { rx, peeked: None }
    }

    fn peek(&mut self) -> Option<&T> {
        if self.peeked.is_none() {
            self.peeked = self.rx.try_recv().ok();
        }

        self.peeked.as_ref()
    }

    fn recv(&mut self) -> Option<T> {
        if self.peeked.is_some() {
            self.peeked.take()
        } else {
            self.rx.try_recv().ok()
        }
    }
}

#[cfg(feature = "pty")]
pub struct Machine<T: teletypewriter::EventedPty, U: EventListener> {
    sender: channel::Sender<Msg>,
    receiver: PeekableReceiver<Msg>,
    pty: T,
    poll: corcovado::Poll,
    terminal: Arc<FairMutex<Crosswords<U>>>,
    event_proxy: U,
    window_id: WindowId,
    route_id: usize,
    tmux_control: bool,
}

#[cfg(feature = "pty")]
#[derive(Default)]
pub struct State {
    write_list: VecDeque<Cow<'static, [u8]>>,
    writing: Option<Writing>,
    parser: handler::Processor,
    /// Deadline of the terminal's active synchronized update, refreshed
    /// whenever the terminal lock is held.
    deadline: Option<Instant>,
    /// Set while the PTY carries a tmux control mode stream, in which case
    /// bytes go here instead of to `parser`.
    tmux: Option<ControlSession>,
}

#[cfg(feature = "pty")]
impl State {
    #[inline]
    fn ensure_next(&mut self) {
        if self.writing.is_none() {
            self.goto_next();
        }
    }

    #[inline]
    fn goto_next(&mut self) {
        self.writing = self.write_list.pop_front().map(Writing::new);
    }

    #[inline]
    fn take_current(&mut self) -> Option<Writing> {
        self.writing.take()
    }

    #[inline]
    fn needs_write(&self) -> bool {
        self.writing.is_some() || !self.write_list.is_empty()
    }

    #[inline]
    fn set_current(&mut self, new: Option<Writing>) {
        self.writing = new;
    }
}

#[cfg(feature = "pty")]
struct Writing {
    source: Cow<'static, [u8]>,
    written: usize,
}

#[cfg(feature = "pty")]
impl Writing {
    #[inline]
    fn new(c: Cow<'static, [u8]>) -> Writing {
        Writing {
            source: c,
            written: 0,
        }
    }

    #[inline]
    fn advance(&mut self, n: usize) {
        self.written += n;
    }

    #[inline]
    fn remaining_bytes(&self) -> &[u8] {
        &self.source[self.written..]
    }

    #[inline]
    fn finished(&self) -> bool {
        self.written >= self.source.len()
    }
}

#[cfg(feature = "pty")]
impl<T, U> Machine<T, U>
where
    T: teletypewriter::EventedPty + Send + 'static,
    U: EventListener + Send + 'static,
{
    pub fn new(
        terminal: Arc<FairMutex<Crosswords<U>>>,
        pty: T,
        event_proxy: U,
        window_id: WindowId,
        route_id: usize,
    ) -> Result<Machine<T, U>, Box<dyn std::error::Error>> {
        let (sender, receiver) = channel::channel();
        let poll = corcovado::Poll::new()?;

        Ok(Machine {
            sender,
            receiver: PeekableReceiver::new(receiver),
            poll,
            pty,
            terminal,
            event_proxy,
            window_id,
            route_id,
            tmux_control: false,
        })
    }

    /// Let `DCS 1000 p` start a tmux control mode session. The frontend must
    /// handle [`RioEvent::TmuxUpdate`] and [`RioEvent::TmuxEnded`].
    pub fn set_tmux_control(&mut self, enabled: bool) {
        self.tmux_control = enabled;
    }

    /// Wake the renderer unless an earlier wakeup is still unconsumed.
    #[inline]
    fn notify_damage(&self, terminal: &mut Crosswords<U>) {
        if !terminal.damage_event_in_flight {
            terminal.damage_event_in_flight = true;
            self.event_proxy
                .send_event(RioEvent::TerminalDamaged(self.route_id), self.window_id);
        }
    }

    /// Read from the PTY and parse into the terminal.
    ///
    /// Reads until the PTY returns `WouldBlock` (or `MAX_LOCKED_READ`
    /// bytes were parsed under one lock hold). A PTY hands back a few
    /// KiB per `read`, so stopping on a short read would pay a full
    /// poll round trip per chunk instead of per burst and cap drain
    /// throughput; the confirming read that ends a burst costs a
    /// single `EAGAIN`.
    #[inline]
    fn pty_read(&mut self, state: &mut State, buf: &mut [u8]) -> io::Result<ReadOutcome> {
        let mut unprocessed = 0;
        let mut processed = 0;
        let mut result = Ok(ReadOutcome::Budget);

        // Reserve the next terminal lock for PTY reading.
        let _terminal_lease = Some(self.terminal.lease());
        let mut terminal = None;
        let mut held_before = None;

        loop {
            // Read from the PTY.
            let cap = (unprocessed + READ_CHUNK).min(buf.len());
            let stopped = match self.pty.reader().read(&mut buf[unprocessed..cap]) {
                Ok(0) => {
                    result = Ok(ReadOutcome::Closed);
                    true
                }
                Ok(got) => {
                    unprocessed += got;
                    false
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    result = Ok(ReadOutcome::Idle);
                    true
                }
                Err(err) => {
                    result = Err(err);
                    true
                }
            };
            if stopped && unprocessed == 0 {
                break;
            }

            // Attempt to lock the terminal.
            let terminal = match &mut terminal {
                Some(terminal) => terminal,
                None => terminal.insert(match self.terminal.try_lock_unfair() {
                    // Force block if we are at the buffer size limit.
                    None if stopped || unprocessed == buf.len() => {
                        self.terminal.lock_unfair()
                    }
                    None => continue,
                    Some(terminal) => terminal,
                }),
            };

            held_before.get_or_insert(terminal.synchronized_output());

            // Parse the incoming bytes.
            self.process(state, &mut **terminal, &buf[..unprocessed]);

            processed += unprocessed;
            unprocessed = 0;

            // Assure we're not blocking the terminal too long unnecessarily.
            if stopped || processed >= MAX_LOCKED_READ {
                break;
            }
        }

        // Notify renderer that new damage is available.
        // Only send if no event is already in flight: the renderer will
        // extract all accumulated damage when it locks the terminal.
        if processed > 0 {
            if let Some(ref mut term) = terminal {
                state.deadline = Self::next_deadline(state, term);
                let held = term.synchronized_output();
                let hold_ended = held_before == Some(true) && !held;
                if hold_ended || (!held && term.peek_damage_event().is_some()) {
                    self.notify_damage(term);
                }
            }
        }

        result
    }

    /// Hand bytes to the VT parser or the tmux session, moving between the
    /// two as control mode starts and ends.
    #[inline]
    fn process(&self, state: &mut State, terminal: &mut Crosswords<U>, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let Some(session) = &mut state.tmux else {
                bytes = &bytes[state.parser.advance(terminal, bytes)..];
                if state.parser.take_tmux_control_start() {
                    state.tmux = Some(ControlSession::new());
                }
                continue;
            };

            let fed = session.feed(bytes);
            bytes = &bytes[fed.consumed..];
            self.flush_tmux(state);
            if let Some(reason) = fed.ended {
                tracing::info!("tmux control mode ended: {reason:?}");
                self.end_tmux(state);
                // The parser still believes it is inside the DCS. A real ST
                // after `%exit` is harmless on top of this one.
                state.parser.advance(terminal, b"\x1b\\");
            }
        }
    }

    /// Queue what the tmux session wants written and publish its state.
    fn flush_tmux(&self, state: &mut State) {
        let Some(session) = &mut state.tmux else {
            return;
        };
        for command in session.take_commands() {
            state.write_list.push_back(Cow::Owned(command));
        }
        if let Some(snapshot) = session.take_snapshot() {
            self.event_proxy.send_event(
                RioEvent::TmuxUpdate(self.route_id, Arc::new(snapshot)),
                self.window_id,
            );
        }
        if let Some(status) = session.take_status() {
            self.event_proxy.send_event(
                RioEvent::TmuxStatus(self.route_id, Arc::new(status)),
                self.window_id,
            );
        }
    }

    fn end_tmux(&self, state: &mut State) {
        if state.tmux.take().is_some() {
            self.event_proxy
                .send_event(RioEvent::TmuxEnded(self.route_id), self.window_id);
        }
    }

    /// The soonest deadline among the terminal, any tmux panes, and the
    /// tmux status line.
    fn next_deadline(state: &State, terminal: &Crosswords<U>) -> Option<Instant> {
        let tmux = state.tmux.as_ref();
        [
            terminal.sync_update_deadline(),
            tmux.and_then(ControlSession::sync_deadline),
            tmux.and_then(ControlSession::status_deadline),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Drain the channel.
    ///
    /// Returns `false` when a shutdown message was received.
    fn drain_recv_channel(&mut self, state: &mut State) -> bool {
        while let Some(msg) = self.receiver.recv() {
            match msg {
                Msg::Input(input) => state.write_list.push_back(input),
                Msg::Resize(window_size) => {
                    let _ = self.pty.set_winsize(window_size.into());
                }
                Msg::Shutdown => return false,
                Msg::TmuxCommand(command) => {
                    if let Some(session) = &mut state.tmux {
                        session.command(&command);
                        self.flush_tmux(state);
                    }
                }
                Msg::TmuxBinding(commands) => {
                    if let Some(session) = &mut state.tmux {
                        session.run_binding(&commands);
                        self.flush_tmux(state);
                    }
                }
                Msg::TmuxPromptFormats(id, formats) => {
                    if let Some(session) = &mut state.tmux {
                        session.expand_prompt_formats(id, &formats);
                        self.flush_tmux(state);
                    }
                }
                Msg::TmuxPromptCommands(commands) => {
                    if let Some(session) = &mut state.tmux {
                        session.run_prompt(&commands);
                        self.flush_tmux(state);
                    }
                }
                Msg::TmuxPaneReply(pane, reply) => {
                    if let Some(session) = &mut state.tmux {
                        session.pane_reply(pane, &reply);
                        self.flush_tmux(state);
                    }
                }
                Msg::TmuxAttachPane(pane, sink) => {
                    if let Some(session) = &mut state.tmux {
                        session.attach_pane(pane, sink);
                        self.flush_tmux(state);
                    }
                }
            }
        }

        true
    }

    #[inline]
    fn pty_write(&mut self, state: &mut State) -> io::Result<()> {
        state.ensure_next();

        'write_many: while let Some(mut current) = state.take_current() {
            'write_one: loop {
                match self.pty.writer().write(current.remaining_bytes()) {
                    Ok(0) => {
                        state.set_current(Some(current));
                        break 'write_many;
                    }
                    Ok(n) => {
                        current.advance(n);
                        if current.finished() {
                            state.goto_next();
                            break 'write_one;
                        }
                    }
                    Err(err) => {
                        state.set_current(Some(current));
                        match err.kind() {
                            ErrorKind::Interrupted | ErrorKind::WouldBlock => {
                                break 'write_many
                            }
                            _ => return Err(err),
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub fn channel(&self) -> channel::Sender<Msg> {
        self.sender.clone()
    }

    pub fn spawn(mut self) -> JoinHandle<(Self, State)> {
        spawn_named("PTY reader", move || {
            let mut state = State::default();
            state.parser.set_tmux_control_allowed(self.tmux_control);
            let mut buf = [0u8; READ_BUFFER_SIZE];
            let reason = self.run(&mut state, &mut buf);
            self.finish(&mut state, &mut buf, reason);
            (self, state)
        })
    }

    fn run(&mut self, state: &mut State, buf: &mut [u8]) -> io::Result<ExitReason> {
        let mut tokens = (0..).map(Into::into);

        // The channel is drained to empty on every wakeup, which clears
        // its readiness and re-arms the next edge transition, so plain
        // edge (no oneshot, no re-registration) is enough. Level would go
        // through the readiness queue's re-enqueue path, which is much
        // more expensive per wakeup.
        let channel_token = tokens.next().unwrap();
        self.poll.register(
            &self.receiver.rx,
            channel_token,
            Ready::readable(),
            PollOpt::edge(),
        )?;

        // The PTY is level-triggered: pty_read may stop before draining
        // the fd (MAX_LOCKED_READ), which would lose an edge, and level
        // registrations stay armed so no re-registration is needed after
        // each event. The write interest must be dropped as soon as the
        // write queue drains or the poll would keep waking up for the
        // writable PTY.
        let poll_opts = PollOpt::level();

        // Register TTY through EventedRW interface.
        self.pty
            .register(&self.poll, &mut tokens, Ready::readable(), poll_opts)?;

        let mut events = Events::with_capacity(1024);
        let mut last_interest = Ready::readable();

        loop {
            // Wakeup the event loop when a deadline was reached.
            let timeout = state
                .deadline
                .map(|deadline| deadline.saturating_duration_since(Instant::now()));

            events.clear();
            if let Err(err) = self.poll.poll(&mut events, timeout) {
                match err.kind() {
                    ErrorKind::Interrupted => continue,
                    _ => return Err(err),
                }
            }

            // Handle synchronized update timeouts and the tmux status line.
            if state
                .deadline
                .is_some_and(|deadline| deadline <= Instant::now())
            {
                let mut terminal = self.terminal.lock();
                if terminal.sync_update_expired(Instant::now()) {
                    terminal.end_sync_update();
                    self.notify_damage(&mut terminal);
                }
                if let Some(session) = &mut state.tmux {
                    session.expire_sync(Instant::now());
                    session.refresh_status(Instant::now());
                }
                self.flush_tmux(state);
                state.deadline = Self::next_deadline(state, &terminal);
            }

            if events.is_empty() && self.receiver.peek().is_none() && !state.needs_write()
            {
                continue;
            }

            // Handle channel events, if there are any.
            if !self.drain_recv_channel(state) {
                return Ok(ExitReason::Shutdown);
            }

            for event in events.iter() {
                match event.token() {
                    // Channel messages were already drained above.
                    token if token == channel_token => (),
                    token if token == self.pty.child_event_token() => {
                        if let Some(teletypewriter::ChildEvent::Exited(status)) =
                            self.pty.next_child_event()
                        {
                            return Ok(ExitReason::ChildExited(status));
                        }
                    }

                    token
                        if token == self.pty.read_token()
                            || token == self.pty.write_token() =>
                    {
                        #[cfg(unix)]
                        let hung_up = UnixReady::from(event.readiness()).is_hup();
                        #[cfg(not(unix))]
                        let hung_up = false;
                        // HUP can accompany unread final output.
                        if event.readiness().is_readable() || hung_up {
                            self.pty_read(state, buf)?;
                        }

                        if !hung_up && event.readiness().is_writable() {
                            self.pty_write(state)?;
                        }
                    }
                    _ => (),
                }
            }

            // Update the PTY registration when write interest changed.
            let mut interest = Ready::readable();
            if state.needs_write() {
                interest.insert(Ready::writable());
            }
            if interest != last_interest {
                self.pty.reregister(&self.poll, interest, poll_opts)?;
                last_interest = interest;
            }
        }
    }

    /// All reader exits, including partial registration failures, finalize here.
    fn finish(
        &mut self,
        state: &mut State,
        buf: &mut [u8],
        reason: io::Result<ExitReason>,
    ) {
        if matches!(reason, Ok(ExitReason::ChildExited(_))) {
            // Do not wait for descendants to close the slave. Drain across
            // parsing budgets, limiting continuously available output to 100 ms
            // between batches (terminal lock waits can extend this interval).
            let deadline = Instant::now() + std::time::Duration::from_millis(100);
            // Windows Closed means the ConPTY ring is momentarily empty
            // (never WouldBlock, and no real EOF exists until the drain's
            // own shutdown closes the pseudoconsole), while the pump
            // thread delivers final output after the exit event. Retry it
            // through a short quiet window, refreshed by each batch of
            // data, so a close is not taxed the full deadline. Unix
            // Closed is a real EOF and ends the drain at once.
            let quiet = std::time::Duration::from_millis(25);
            let mut quiet_deadline = Instant::now() + quiet;
            loop {
                match self.pty_read(state, buf) {
                    Ok(ReadOutcome::Budget) if Instant::now() < deadline => {
                        quiet_deadline = Instant::now() + quiet;
                        continue;
                    }
                    Ok(ReadOutcome::Closed)
                        if cfg!(windows)
                            && Instant::now() < deadline
                            && Instant::now() < quiet_deadline =>
                    {
                        std::thread::sleep(std::time::Duration::from_millis(2));
                        continue;
                    }
                    Err(err) => tracing::debug!("PTY final drain: {err}"),
                    _ => (),
                }
                break;
            }
        }

        // Restores the hidden session first, so that the exit below closes
        // it like any other tab instead of finding nothing to close.
        self.end_tmux(state);

        // Flush exactly once before publishing any exit notification.
        let pending_sync = {
            let mut terminal = self.terminal.lock();
            let pending = terminal.synchronized_output();
            terminal.end_sync_update();
            if pending {
                self.notify_damage(&mut terminal);
            }
            pending
        };
        match &reason {
            Ok(ExitReason::ChildExited(status)) => {
                self.event_proxy.send_event(
                    RioEvent::ChildExited(self.route_id, *status),
                    self.window_id,
                );
                self.terminal.lock().exit();
            }
            // A reader failure also closes the terminal, since shutdown()
            // below kills the child. The close is driven by exit() (it
            // emits CloseTerminal, the event frontends act on); the
            // ChildExited alongside is informational for embedders.
            // Removing the exit() would leave a dead pane open forever.
            Err(err) => {
                error!("PTY reader failed: {err}");
                self.event_proxy.send_event(
                    RioEvent::ChildExited(self.route_id, None),
                    self.window_id,
                );
                self.terminal.lock().exit();
            }
            Ok(ExitReason::Shutdown) => (),
        }
        if pending_sync || !matches!(reason, Ok(ExitReason::Shutdown)) {
            self.event_proxy
                .send_event(RioEvent::Render, self.window_id);
        }
        if let Err(err) = self.pty.shutdown() {
            error!("PTY shutdown failed: {err}");
        }
        // These objects are retained in the returned Machine. Deregistration is
        // best effort because setup may have failed before registering them.
        let _ = self.poll.deregister(&self.receiver.rx);
        let _ = self.pty.deregister(&self.poll);
    }
}
