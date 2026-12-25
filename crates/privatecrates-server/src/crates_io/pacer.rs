//! The pace of crates.io requests: at most one a second, as crates.io's data access policy asks, shared by every
//! request, with the lookups a publish waits on taking each free turn before any other request.

use std::{collections::VecDeque, pin::pin, sync::Mutex, time::Duration};

use tokio::{sync::Notify, time::Instant};

/// crates.io's data access policy asks for at most one request per second.
const MIN_INTERVAL: Duration = Duration::from_secs(1);

/// The most [`Priority::Other`] callers that wait at once. One more is refused at once rather than queued, so that
/// search and the checks of published names never build a queue a publish would wait behind if its priority failed.
const OTHER_WAITING_MAX: usize = 16;

/// Whose request a turn is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Priority {
    /// A lookup a publish waits on: it takes the next free turn ahead of every [`Priority::Other`] caller.
    Publish,
    /// Search, and the checks of names already published.
    Other,
}

/// [`OTHER_WAITING_MAX`] callers of [`Priority::Other`] already wait.
#[derive(Debug)]
pub(super) struct Busy;

pub(super) struct Pacer {
    /// Locked only for O(1) work, or a scan of at most the waiters; never across an await.
    schedule: Mutex<Schedule>,
    /// Wakes the waiters whenever the head of the queues may have changed: a turn taken, or a place left.
    changed: Notify,
}

struct Schedule {
    /// When the next turn may be taken.
    next_free: Instant,
    next_id: u64,
    /// The waiters of each priority, in the order they came.
    publish: VecDeque<u64>,
    other: VecDeque<u64>,
}

enum Decision {
    /// The turn is the caller's, and was recorded.
    Granted,
    /// The caller is next, and its turn is free at this time.
    Next(Instant),
    /// Another caller is ahead.
    Behind,
}

impl Schedule {
    fn join(&mut self, priority: Priority) -> Result<u64, Busy> {
        let queue = match priority {
            Priority::Publish => &mut self.publish,
            Priority::Other if self.other.len() >= OTHER_WAITING_MAX => return Err(Busy),
            Priority::Other => &mut self.other,
        };
        let id = self.next_id;
        self.next_id += 1;
        queue.push_back(id);
        Ok(id)
    }

    fn decide(&mut self, id: u64, now: Instant) -> Decision {
        let queue = if self.publish.is_empty() {
            &mut self.other
        } else {
            &mut self.publish
        };
        if queue.front() != Some(&id) {
            return Decision::Behind;
        }
        if now < self.next_free {
            return Decision::Next(self.next_free);
        }
        queue.pop_front();
        self.next_free = now + MIN_INTERVAL;
        Decision::Granted
    }

    fn leave(&mut self, id: u64) {
        self.publish.retain(|&waiter| waiter != id);
        self.other.retain(|&waiter| waiter != id);
    }
}

impl Pacer {
    pub(super) fn new() -> Self {
        Self {
            schedule: Mutex::new(Schedule {
                next_free: Instant::now(),
                next_id: 0,
                publish: VecDeque::new(),
                other: VecDeque::new(),
            }),
            changed: Notify::new(),
        }
    }

    fn schedule(&self) -> std::sync::MutexGuard<'_, Schedule> {
        self.schedule
            .lock()
            .expect("nothing panics while the schedule is locked")
    }

    /// Resolves when this caller may send one request to crates.io, the turn taken. Dropped before then, the caller
    /// leaves its place and the next one takes the turn.
    pub(super) async fn turn(&self, priority: Priority) -> Result<(), Busy> {
        let id = self.schedule().join(priority)?;
        let mut place = Place {
            pacer: self,
            waiting: Some(id),
        };
        loop {
            // Listening before deciding: a change made after the decision still wakes this caller.
            let mut changed = pin!(self.changed.notified());
            changed.as_mut().enable();
            let decision = self.schedule().decide(id, Instant::now());
            match decision {
                Decision::Granted => {
                    place.waiting = None;
                    self.changed.notify_waiters();
                    return Ok(());
                }
                // Only a turn taken or a place left puts another caller first, and a publish that comes takes the turn
                // at the same time: this caller decides again then.
                Decision::Next(at) => tokio::time::sleep_until(at).await,
                Decision::Behind => changed.await,
            }
        }
    }
}

/// A caller's place in the queue, left when it is dropped before its turn.
struct Place<'a> {
    pacer: &'a Pacer,
    waiting: Option<u64>,
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.waiting {
            self.pacer.schedule().leave(id);
            self.pacer.changed.notify_waiters();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use futures_util::FutureExt;

    use super::*;

    /// A pacer whose next turn is a full interval away, with [`OTHER_WAITING_MAX`] `Other` callers queued for it,
    /// each noting when its turn came.
    async fn queued_others() -> (Arc<Pacer>, Instant, Vec<tokio::task::JoinHandle<Instant>>) {
        let pacer = Arc::new(Pacer::new());
        let start = Instant::now();
        pacer.turn(Priority::Other).await.unwrap();
        let others = (0..OTHER_WAITING_MAX)
            .map(|_| {
                let pacer = pacer.clone();
                tokio::spawn(async move {
                    pacer.turn(Priority::Other).await.unwrap();
                    Instant::now()
                })
            })
            .collect();
        // A paused clock moves only once every task waits, so every Other has its place after this.
        tokio::time::sleep(Duration::from_millis(1)).await;
        (pacer, start, others)
    }

    #[tokio::test(start_paused = true)]
    async fn a_publish_turn_comes_within_one_interval_of_queued_searches() {
        let (pacer, _, others) = queued_others().await;
        let arrival = Instant::now();
        pacer.turn(Priority::Publish).await.unwrap();
        let publish = Instant::now();
        assert!(publish - arrival <= MIN_INTERVAL, "{:?}", publish - arrival);
        for other in others {
            assert!(other.await.unwrap() > publish);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_seventeenth_waiting_other_is_busy_at_once() {
        let (pacer, start, _others) = queued_others().await;
        assert!(matches!(
            pacer.turn(Priority::Other).now_or_never(),
            Some(Err(Busy))
        ));
        pacer.turn(Priority::Publish).await.unwrap();
        assert_eq!(Instant::now(), start + MIN_INTERVAL);
    }

    #[derive(Clone, Copy)]
    struct Arrival {
        priority: Priority,
        offset: Duration,
        cancel_after: Option<Duration>,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Event {
        Arrived(Priority),
        Granted,
        Refused,
        Cancelled,
    }

    /// Up to 40 arrivals over 3 s, a third of them publishes, half of them dropped up to 3 s after they came.
    fn arrivals(seed: u64) -> Vec<Arrival> {
        let mut state = seed;
        // splitmix64.
        let mut below = move |bound: u64| {
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            (z ^ (z >> 31)) % bound
        };
        let count = below(41);
        (0..count)
            .map(|_| Arrival {
                priority: if below(3) == 0 {
                    Priority::Publish
                } else {
                    Priority::Other
                },
                offset: Duration::from_millis(below(3001)),
                cancel_after: (below(2) == 0).then(|| Duration::from_millis(below(3001))),
            })
            .collect()
    }

    /// Every caller's arrival and outcome, in the order they happened. A caller notes its arrival and asks for its
    /// turn in one poll, and notes the outcome in the poll that sees it, so the log's order is the pacer's.
    async fn run(arrivals: &[Arrival]) -> Vec<(Instant, usize, Event)> {
        let pacer = Arc::new(Pacer::new());
        let log = Arc::new(Mutex::new(Vec::new()));
        let start = Instant::now();
        let callers: Vec<_> = arrivals
            .iter()
            .copied()
            .enumerate()
            .map(|(caller, arrival)| {
                let (pacer, log) = (pacer.clone(), log.clone());
                tokio::spawn(async move {
                    tokio::time::sleep_until(start + arrival.offset).await;
                    let note = |event| log.lock().unwrap().push((Instant::now(), caller, event));
                    note(Event::Arrived(arrival.priority));
                    let turn = pacer.turn(arrival.priority);
                    let outcome = match arrival.cancel_after {
                        Some(after) => tokio::time::timeout(after, turn).await.ok(),
                        None => Some(turn.await),
                    };
                    note(match outcome {
                        Some(Ok(())) => Event::Granted,
                        Some(Err(Busy)) => Event::Refused,
                        None => Event::Cancelled,
                    });
                })
            })
            .collect();
        for caller in callers {
            caller.await.unwrap();
        }
        std::mem::take(&mut log.lock().unwrap())
    }

    /// Replays the log against the rule: each turn goes to the first waiting publish, or with none to the first
    /// waiting Other, at the first time both a full interval has passed since the last turn and someone waits; an
    /// Other is refused exactly when [`OTHER_WAITING_MAX`] already wait; a dropped caller has left its place.
    fn check(log: &[(Instant, usize, Event)]) -> Result<(), String> {
        let (mut publish, mut other) = (VecDeque::new(), VecDeque::new());
        let mut last_turn: Option<Instant> = None;
        // Since when someone has waited without a break.
        let mut waiting_since: Option<Instant> = None;
        let mut to_refuse = None;
        for &(at, caller, event) in log {
            if let Some(refused) = to_refuse.take()
                && (refused, Event::Refused) != (caller, event)
            {
                return Err(format!(
                    "caller {refused} waits with {OTHER_WAITING_MAX} Others ahead"
                ));
            }
            match event {
                Event::Arrived(priority) => {
                    waiting_since.get_or_insert(at);
                    match priority {
                        Priority::Publish => publish.push_back(caller),
                        Priority::Other if other.len() == OTHER_WAITING_MAX => {
                            to_refuse = Some(caller)
                        }
                        Priority::Other => other.push_back(caller),
                    }
                }
                Event::Refused if to_refuse.is_none() => {
                    return Err(format!(
                        "caller {caller} refused with {} Others waiting",
                        other.len()
                    ));
                }
                Event::Refused => {}
                Event::Granted => {
                    let queue = if publish.is_empty() {
                        &mut other
                    } else {
                        &mut publish
                    };
                    if queue.pop_front() != Some(caller) {
                        return Err(format!("caller {caller} took a turn out of order"));
                    }
                    let since = waiting_since.expect("a caller was waiting");
                    let due = last_turn.map_or(since, |last| since.max(last + MIN_INTERVAL));
                    if at != due {
                        return Err(format!(
                            "caller {caller}'s turn came {:?} after it was due",
                            at - due
                        ));
                    }
                    last_turn = Some(at);
                }
                Event::Cancelled => {
                    let before = publish.len() + other.len();
                    publish.retain(|&waiter| waiter != caller);
                    other.retain(|&waiter| waiter != caller);
                    if publish.len() + other.len() == before {
                        return Err(format!("caller {caller} was dropped while not waiting"));
                    }
                }
            }
            if publish.is_empty() && other.is_empty() {
                waiting_since = None;
            }
        }
        Ok(())
    }

    /// A seeded loop rather than proptest: the server builds no proptest, and each case runs on the paused clock.
    #[tokio::test(start_paused = true)]
    async fn turns_are_one_interval_apart_and_publish_goes_first() {
        for seed in 0..200 {
            let arrivals = arrivals(seed);
            let log = run(&arrivals).await;
            if let Err(e) = check(&log) {
                panic!("seed {seed}: {e}");
            }
        }
    }
}
