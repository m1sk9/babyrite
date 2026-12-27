//! Receiving gateway events, with a limit on how long a reconnect may stall.
//!
//! The shard reconnects on its own, but has no timeout of its own while it
//! waits for the old connection to close, for Hello, or for the session to
//! start or resume. [`Gateway`] replaces a shard that is stuck in such a wait.

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod fake_server;

use futures_util::Stream;
use std::time::Duration;
use tokio::time::timeout;
use twilight_gateway::{
    ConfigBuilder, Event, EventTypeFlags, Message, Shard, ShardState, StreamExt as _,
    error::ReceiveMessageError,
};

/// How long a shard without an active session may stay silent.
///
/// Not shorter, because replacing a shard resets its backoff. While connection
/// attempts fail, the shard is silent for up to 265 s: twilight's backoff is
/// capped at 255 s and an attempt at 10 s. The rest is for the handshake,
/// including up to 5 s in the identify queue.
const STALL_TIMEOUT: Duration = Duration::from_secs(300);

/// A shard that is replaced when it stalls.
pub struct Gateway {
    shard: Shard,
    stall_timeout: Duration,
    /// Replacements since the session was last active.
    replacements: u32,
}

impl Gateway {
    pub const fn new(shard: Shard) -> Self {
        Self {
            shard,
            stall_timeout: STALL_TIMEOUT,
            replacements: 0,
        }
    }

    /// Waits for the next wanted event, or `None` once the shard closed for a
    /// reason that reconnecting cannot fix.
    pub async fn next_event(
        &mut self,
        wanted: EventTypeFlags,
    ) -> Option<Result<Event, ReceiveMessageError>> {
        loop {
            match next_event_or_stall(&mut self.shard, wanted, self.stall_timeout).await {
                Ok(item) => {
                    if self.shard.state() == ShardState::Active {
                        self.replacements = 0;
                    }
                    return item;
                }
                Err(Stalled {
                    state: ShardState::FatallyClosed,
                }) => return None,
                Err(Stalled { state }) => self.replace_shard(state),
            }
        }
    }

    /// Replaces the shard with one that has not connected yet.
    ///
    /// The process does not exit instead, because only the identify queue knows
    /// how many IDENTIFYs are left today, and Discord resets the bot token at
    /// the limit. The new shard shares the queue through its config. The queue
    /// skips the request of a dropped shard without counting it.
    ///
    /// The old connection is dropped without a close frame: waiting for the
    /// reply may be what stalled, and code 1000 would end the session.
    fn replace_shard(&mut self, state: ShardState) {
        self.replacements = self.replacements.saturating_add(1);

        // Only the first replacement resumes, in case resuming is what stalls.
        let session = self
            .shard
            .session()
            .filter(|_| self.replacements == 1)
            .cloned();
        tracing::warn!(
            ?state,
            attempt = self.replacements,
            resume = session.is_some(),
            "gateway connection stalled; replacing it"
        );

        let mut config = ConfigBuilder::from(self.shard.config().clone());
        if let Some(session) = session {
            config = config.session(session);
            if let Some(url) = self.shard.resume_url() {
                config = config.resume_url(url.to_owned());
            }
        }
        self.shard = Shard::with_config(self.shard.id(), config.build());
    }
}

/// A source of gateway messages that knows the state of its session.
trait Connection: Stream<Item = Result<Message, ReceiveMessageError>> + Unpin {
    fn state(&self) -> ShardState;
}

impl Connection for Shard {
    fn state(&self) -> ShardState {
        Self::state(self)
    }
}

/// The shard has no active session and has stopped making progress.
#[derive(Debug)]
struct Stalled {
    state: ShardState,
}

/// Waits for the next wanted event, but not on a shard that has stalled.
///
/// An active session may be silent for any length of time, because twilight
/// detects a dead connection from its heartbeats. Without one, every item,
/// including a failed connection attempt, restarts the time limit.
///
/// A shard whose connection keeps ending in a clean EOF without a close frame
/// yields no item, so it counts as stalled although it is still retrying. That
/// is harmless: twilight does not back off between those attempts either. A
/// reset connection does yield an item.
async fn next_event_or_stall(
    connection: &mut impl Connection,
    wanted: EventTypeFlags,
    stall_timeout: Duration,
) -> Result<Option<Result<Event, ReceiveMessageError>>, Stalled> {
    loop {
        let before = connection.state();
        if let Ok(item) = timeout(stall_timeout, connection.next_event(wanted)).await {
            return Ok(item);
        }
        let state = connection.state();
        if is_stalled(before, state) {
            return Err(Stalled { state });
        }
    }
}

/// Whether a full silent time limit between these two states is a stall.
///
/// `before` matters because a shard can lose its session without yielding an
/// item, possibly just before the time limit. A stall is therefore detected
/// after one to two time limits.
fn is_stalled(before: ShardState, after: ShardState) -> bool {
    before != ShardState::Active && after != ShardState::Active
}

#[cfg(test)]
mod tests {
    use super::{
        fake_server::{FakeServer, IDENTIFY, RESUME, Reply},
        *,
    };
    use crate::WANTED_EVENTS;
    use std::{
        collections::VecDeque,
        pin::Pin,
        task::{Context, Poll, ready},
    };
    use tokio::time::{Instant, Sleep, sleep};
    use twilight_gateway::{Intents, ShardId, queue::InMemoryQueue};
    use twilight_model::gateway::CloseFrame;

    const DISCONNECTED: ShardState = ShardState::Disconnected {
        reconnect_attempts: 0,
    };
    const RESUMED: &str = r#"{"op":0,"t":"RESUMED","s":1,"d":{}}"#;
    const HEARTBEAT_ACK: &str = r#"{"op":11,"d":null}"#;

    enum Output {
        Silent,
        Message(Message),
        End,
    }

    struct Step {
        after: Duration,
        state: ShardState,
        output: Output,
    }

    /// Plays its steps in order, then stays pending forever.
    struct FakeConnection {
        state: ShardState,
        steps: VecDeque<Step>,
        delay: Option<Pin<Box<Sleep>>>,
    }

    impl FakeConnection {
        fn new(state: ShardState) -> Self {
            Self {
                state,
                steps: VecDeque::new(),
                delay: None,
            }
        }

        fn then(mut self, after: Duration, state: ShardState, output: Output) -> Self {
            self.steps.push_back(Step {
                after,
                state,
                output,
            });
            self
        }
    }

    impl Stream for FakeConnection {
        type Item = Result<Message, ReceiveMessageError>;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            loop {
                let Some(after) = self.steps.front().map(|step| step.after) else {
                    return Poll::Pending;
                };
                let delay = self.delay.get_or_insert_with(|| Box::pin(sleep(after)));
                ready!(delay.as_mut().poll(cx));

                self.delay = None;
                let step = self.steps.pop_front().expect("a step is due");
                self.state = step.state;
                match step.output {
                    Output::Silent => {}
                    Output::Message(message) => return Poll::Ready(Some(Ok(message))),
                    Output::End => return Poll::Ready(None),
                }
            }
        }
    }

    impl Connection for FakeConnection {
        fn state(&self) -> ShardState {
            self.state
        }
    }

    fn text(json: &str) -> Output {
        Output::Message(Message::Text(json.to_owned()))
    }

    fn close() -> Output {
        Output::Message(Message::Close(Some(CloseFrame::RESUME)))
    }

    #[tokio::test(start_paused = true)]
    async fn silent_shard_without_a_session_stalls_after_the_timeout() {
        for state in [
            DISCONNECTED,
            ShardState::Identifying,
            ShardState::Resuming,
            ShardState::FatallyClosed,
        ] {
            let start = Instant::now();
            let received = next_event_or_stall(
                &mut FakeConnection::new(state),
                WANTED_EVENTS,
                STALL_TIMEOUT,
            )
            .await;

            assert!(matches!(received, Err(Stalled { state: stalled }) if stalled == state));
            assert_eq!(start.elapsed(), STALL_TIMEOUT);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn silent_active_session_never_stalls() {
        let day = Duration::from_secs(24 * 60 * 60);
        let mut connection =
            FakeConnection::new(ShardState::Active).then(day, DISCONNECTED, close());

        let received = next_event_or_stall(&mut connection, WANTED_EVENTS, STALL_TIMEOUT).await;

        assert!(matches!(received, Ok(Some(Ok(Event::GatewayClose(_))))));
    }

    #[tokio::test(start_paused = true)]
    async fn heartbeat_acks_do_not_hide_a_stalled_resume() {
        let mut connection = FakeConnection::new(ShardState::Resuming);
        for _ in 0..20 {
            connection = connection.then(
                Duration::from_secs(41),
                ShardState::Resuming,
                text(HEARTBEAT_ACK),
            );
        }

        let received = next_event_or_stall(&mut connection, WANTED_EVENTS, STALL_TIMEOUT).await;

        assert!(matches!(
            received,
            Err(Stalled {
                state: ShardState::Resuming
            })
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_after_the_longest_backoff_does_not_stall() {
        let backoff_and_connect = Duration::from_secs(255 + 10);
        let identify_queue = Duration::from_secs(5);
        let mut connection = FakeConnection::new(DISCONNECTED)
            .then(backoff_and_connect, ShardState::Identifying, Output::Silent)
            .then(identify_queue, ShardState::Active, text(RESUMED));

        let received = next_event_or_stall(&mut connection, WANTED_EVENTS, STALL_TIMEOUT).await;

        assert!(matches!(received, Ok(Some(Ok(Event::Resumed)))));
    }

    #[tokio::test(start_paused = true)]
    async fn failed_attempts_during_a_long_outage_never_stall() {
        let attempts = 100;
        let mut connection = FakeConnection::new(DISCONNECTED);
        for _ in 0..attempts {
            // Not valid JSON, so it yields an error like a failed attempt does.
            connection = connection.then(Duration::from_secs(265), DISCONNECTED, text("{"));
        }

        for _ in 0..attempts {
            let received = next_event_or_stall(&mut connection, WANTED_EVENTS, STALL_TIMEOUT).await;
            assert!(matches!(received, Ok(Some(Err(_)))));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn session_lost_silently_gets_a_full_timeout_to_return() {
        let mut connection = FakeConnection::new(ShardState::Active)
            .then(
                STALL_TIMEOUT - Duration::from_secs(1),
                DISCONNECTED,
                Output::Silent,
            )
            .then(Duration::from_secs(200), ShardState::Active, text(RESUMED));

        let received = next_event_or_stall(&mut connection, WANTED_EVENTS, STALL_TIMEOUT).await;

        assert!(matches!(received, Ok(Some(Ok(Event::Resumed)))));
    }

    #[tokio::test(start_paused = true)]
    async fn session_regained_within_the_timeout_does_not_stall() {
        let mut connection = FakeConnection::new(ShardState::Resuming)
            .then(
                Duration::from_secs(1),
                ShardState::Active,
                text(HEARTBEAT_ACK),
            )
            .then(STALL_TIMEOUT * 2, DISCONNECTED, close());

        let received = next_event_or_stall(&mut connection, WANTED_EVENTS, STALL_TIMEOUT).await;

        assert!(matches!(received, Ok(Some(Ok(Event::GatewayClose(_))))));
    }

    #[tokio::test(start_paused = true)]
    async fn session_lost_silently_stalls_if_it_never_returns() {
        let mut connection = FakeConnection::new(ShardState::Active).then(
            Duration::from_secs(1),
            DISCONNECTED,
            Output::Silent,
        );

        let start = Instant::now();
        let received = next_event_or_stall(&mut connection, WANTED_EVENTS, STALL_TIMEOUT).await;

        assert!(matches!(received, Err(Stalled { .. })));
        assert_eq!(start.elapsed(), STALL_TIMEOUT * 2);
    }

    #[tokio::test(start_paused = true)]
    async fn end_of_the_stream_is_a_close_and_not_a_stall() {
        let mut connection = FakeConnection::new(DISCONNECTED).then(
            Duration::from_secs(1),
            ShardState::FatallyClosed,
            Output::End,
        );

        let received = next_event_or_stall(&mut connection, WANTED_EVENTS, STALL_TIMEOUT).await;

        assert!(matches!(received, Ok(None)));
    }

    #[tokio::test(start_paused = true)]
    async fn silent_reconnect_loop_counts_as_a_stall() {
        let mut connection = FakeConnection::new(DISCONNECTED);
        for _ in 0..100 {
            connection = connection
                .then(
                    Duration::from_secs(5),
                    ShardState::Identifying,
                    Output::Silent,
                )
                .then(Duration::ZERO, DISCONNECTED, Output::Silent);
        }

        let received = next_event_or_stall(&mut connection, WANTED_EVENTS, STALL_TIMEOUT).await;

        assert!(matches!(received, Err(Stalled { .. })));
    }

    // The tests below run a real shard against a server on localhost. They use
    // real time, because the paused clock would skip ahead of the sockets.

    // Not a divisor of the queue's 5 s interval: a replacement at the moment an
    // IDENTIFY is allowed would send a second one or waste the permit.
    const SHORT_STALL_TIMEOUT: Duration = Duration::from_millis(1500);

    fn gateway(server: &FakeServer, queue: InMemoryQueue) -> Gateway {
        let config = ConfigBuilder::new("token".into(), Intents::GUILDS)
            .proxy_url(server.url.clone())
            .queue(queue)
            .build();
        Gateway {
            stall_timeout: SHORT_STALL_TIMEOUT,
            ..Gateway::new(Shard::with_config(ShardId::ONE, config))
        }
    }

    async fn next(gateway: &mut Gateway) -> Option<Event> {
        timeout(Duration::from_secs(30), gateway.next_event(WANTED_EVENTS))
            .await
            .expect("the gateway recovers")
            .map(|item| item.expect("a valid event"))
    }

    #[tokio::test]
    async fn stalled_shard_is_replaced_and_resumes_its_session() {
        let server = FakeServer::start(|op, count| match (op, count) {
            (IDENTIFY, _) => Reply::ReadyThenDisconnect,
            (_, 1) => Reply::Nothing,
            _ => Reply::Resumed,
        })
        .await;
        let mut gateway = gateway(&server, InMemoryQueue::default());

        assert!(matches!(next(&mut gateway).await, Some(Event::Ready(_))));
        assert!(matches!(next(&mut gateway).await, Some(Event::Resumed)));
        assert_eq!(server.requests(), [IDENTIFY, RESUME, RESUME]);
        assert_eq!(gateway.replacements, 0);
    }

    #[tokio::test]
    async fn stalled_resume_is_followed_by_a_new_session() {
        let server = FakeServer::start(|op, count| match (op, count) {
            (IDENTIFY, 1) => Reply::ReadyThenDisconnect,
            (IDENTIFY, _) => Reply::Ready,
            _ => Reply::Nothing,
        })
        .await;
        let mut gateway = gateway(&server, InMemoryQueue::default());

        assert!(matches!(next(&mut gateway).await, Some(Event::Ready(_))));
        assert!(matches!(next(&mut gateway).await, Some(Event::Ready(_))));
        assert_eq!(server.requests(), [IDENTIFY, RESUME, RESUME, IDENTIFY]);
    }

    #[tokio::test]
    async fn repeated_disconnects_without_a_close_frame_end_in_a_new_session() {
        let server = FakeServer::start(|op, count| match (op, count) {
            (IDENTIFY, 1) => Reply::ReadyThenDisconnect,
            (IDENTIFY, _) => Reply::Ready,
            _ => Reply::Disconnect,
        })
        .await;
        let mut gateway = gateway(&server, InMemoryQueue::default());

        assert!(matches!(next(&mut gateway).await, Some(Event::Ready(_))));
        assert!(matches!(next(&mut gateway).await, Some(Event::Ready(_))));

        let mut requests = server.requests();
        assert_eq!(requests.pop(), Some(IDENTIFY));
        assert_eq!(requests.remove(0), IDENTIFY);
        assert!(requests.len() > 2 && requests.iter().all(|op| *op == RESUME));
    }

    #[tokio::test]
    async fn replacements_do_not_identify_beyond_the_daily_limit() {
        let refill = Duration::from_millis(4500);
        let server = FakeServer::start(|_, _| Reply::Ready).await;
        let mut gateway = gateway(&server, InMemoryQueue::new(1, 0, refill, 1000));

        let start = Instant::now();
        assert!(matches!(next(&mut gateway).await, Some(Event::Ready(_))));

        assert!(start.elapsed() >= refill);
        assert!(server.connections() > 2);
        assert_eq!(server.requests(), [IDENTIFY]);
    }

    #[tokio::test]
    async fn fatal_close_ends_the_stream_without_a_replacement() {
        let server = FakeServer::start(|_, _| Reply::Close(4004)).await;
        let mut gateway = gateway(&server, InMemoryQueue::default());

        assert!(matches!(
            next(&mut gateway).await,
            Some(Event::GatewayClose(_))
        ));
        assert!(next(&mut gateway).await.is_none());
        assert_eq!(server.connections(), 1);
    }
}
