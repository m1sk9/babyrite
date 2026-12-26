//! Receiving gateway events, with a limit on how long a reconnect may stall.
//!
//! The shard reconnects on its own, but has no timeout of its own while it
//! waits for the old connection to close, for Hello, or for the session to
//! start or resume. [`next_event`] reports such a wait as [`Stalled`].

use futures_util::Stream;
use std::time::Duration;
use tokio::time::timeout;
use twilight_gateway::{
    Event, EventTypeFlags, Message, Shard, ShardState, StreamExt as _, error::ReceiveMessageError,
};

/// How long a shard without an active session may stay silent.
///
/// The longest silence of a shard that is still retrying is 265 s: twilight's
/// backoff is capped at 255 s and a connection attempt at 10 s. The rest is
/// for the handshake, including up to 5 s in the identify queue.
///
/// Not shorter, because each restart may cost an IDENTIFY: this allows at most
/// 288 a day, while Discord resets the bot token at 1000.
pub const STALL_TIMEOUT: Duration = Duration::from_secs(300);

/// A source of gateway messages that knows the state of its session.
pub trait Connection: Stream<Item = Result<Message, ReceiveMessageError>> + Unpin {
    fn state(&self) -> ShardState;
}

impl Connection for Shard {
    fn state(&self) -> ShardState {
        Self::state(self)
    }
}

/// The shard has no active session and has stopped making progress.
#[derive(Debug, thiserror::Error)]
#[error("gateway connection stalled")]
pub struct Stalled {
    pub state: ShardState,
}

/// Waits for the next wanted event, or `None` once the shard closed for good.
///
/// An active session may be silent for any length of time, because twilight
/// detects a dead connection from its heartbeats. Without one, every item,
/// including a failed connection attempt, restarts the time limit: a shard
/// that still retries during a Discord outage gains nothing from a restart.
pub async fn next_event(
    connection: &mut impl Connection,
    wanted: EventTypeFlags,
) -> Result<Option<Result<Event, ReceiveMessageError>>, Stalled> {
    loop {
        let before = connection.state();
        if let Ok(item) = timeout(STALL_TIMEOUT, connection.next_event(wanted)).await {
            return Ok(item);
        }
        let state = connection.state();
        if is_stalled(before, state) {
            return Err(Stalled { state });
        }
    }
}

/// Whether a silent [`STALL_TIMEOUT`] between these two states is a stall.
///
/// `before` matters because a shard can lose its session without yielding an
/// item, possibly just before the time limit.
fn is_stalled(before: ShardState, after: ShardState) -> bool {
    before != ShardState::Active && after != ShardState::Active
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WANTED_EVENTS;
    use std::{
        collections::VecDeque,
        pin::Pin,
        task::{Context, Poll, ready},
    };
    use tokio::time::{Instant, Sleep, sleep};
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
            let received = next_event(&mut FakeConnection::new(state), WANTED_EVENTS).await;

            assert!(matches!(received, Err(Stalled { state: stalled }) if stalled == state));
            assert_eq!(start.elapsed(), STALL_TIMEOUT);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn silent_active_session_never_stalls() {
        let day = Duration::from_secs(24 * 60 * 60);
        let mut connection =
            FakeConnection::new(ShardState::Active).then(day, DISCONNECTED, close());

        let received = next_event(&mut connection, WANTED_EVENTS).await;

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

        let received = next_event(&mut connection, WANTED_EVENTS).await;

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

        let received = next_event(&mut connection, WANTED_EVENTS).await;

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
            let received = next_event(&mut connection, WANTED_EVENTS).await;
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

        let received = next_event(&mut connection, WANTED_EVENTS).await;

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

        let received = next_event(&mut connection, WANTED_EVENTS).await;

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
        let received = next_event(&mut connection, WANTED_EVENTS).await;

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

        let received = next_event(&mut connection, WANTED_EVENTS).await;

        assert!(matches!(received, Ok(None)));
    }
}
