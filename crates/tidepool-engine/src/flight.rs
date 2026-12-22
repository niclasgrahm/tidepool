//! One computation per question at a time: whoever asks what is already
//! being computed waits for that answer instead of computing its own.
//!
//! Sessions refreshed side by side ask the same questions at the same
//! moment, before the first answer is in any cache.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

/// A question: the epoch it is asked at, and what it asks.
type Question = (u64, String);

/// How a computation ended: `None` when it failed or panicked.
type Landing<T> = Option<T>;

struct Flight<T> {
    landing: Mutex<Option<Landing<T>>>,
    landed: Condvar,
}

/// The computations going on.
pub(crate) struct Flights<T> {
    going: Mutex<HashMap<Question, Arc<Flight<T>>>>,
}

/// What to do about a question.
pub(crate) enum Turn<'a, T: Clone> {
    /// Compute it, and [`Lead::land`] the answer. First look for an answer
    /// that was kept since you last looked.
    Lead(Lead<'a, T>),
    /// Someone else just did.
    Landed(T),
    /// Compute it for yourself: waiting isn't possible here, or whoever was
    /// waited for has no answer.
    Alone,
}

/// The one computing a question. Dropped without an answer (an error, a
/// panic) it still lets those waiting go on.
pub(crate) struct Lead<'a, T: Clone> {
    flights: &'a Flights<T>,
    question: Question,
    flight: Arc<Flight<T>>,
    answer: Landing<T>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // nothing here is left half-written by a panic
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<T> Default for Flights<T> {
    fn default() -> Self {
        Self {
            going: Mutex::new(HashMap::new()),
        }
    }
}

impl<T: Clone> Flights<T> {
    /// Take part in answering `query` as of `epoch`, waiting if someone
    /// else is computing it.
    pub(crate) fn join(&self, epoch: u64, query: &str) -> Turn<'_, T> {
        let question = (epoch, query.to_string());
        let flight = {
            let mut going = lock(&self.going);
            if let Some(flight) = going.get(&question) {
                Arc::clone(flight)
            } else {
                let flight = Arc::new(Flight {
                    landing: Mutex::new(None),
                    landed: Condvar::new(),
                });
                going.insert(question.clone(), Arc::clone(&flight));
                return Turn::Lead(Lead {
                    flights: self,
                    question,
                    flight,
                    answer: None,
                });
            }
        };
        if !may_wait() {
            return Turn::Alone;
        }
        let mut landing = lock(&flight.landing);
        loop {
            match &*landing {
                Some(Some(answer)) => return Turn::Landed(answer.clone()),
                Some(None) => return Turn::Alone,
                None => {
                    landing = flight
                        .landed
                        .wait(landing)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            }
        }
    }
}

/// Whether this thread may wait for another's computation. One of the
/// pool's can't: the computation needs the pool, perhaps this very thread.
pub(crate) fn may_wait() -> bool {
    rayon::current_thread_index().is_none()
}

impl<T: Clone> Lead<'_, T> {
    /// The answer, for everyone waiting. Keep it in its cache first: who
    /// asks after this finds it only there.
    pub(crate) fn land(mut self, answer: T) {
        self.answer = Some(answer);
    }
}

impl<T: Clone> Drop for Lead<'_, T> {
    fn drop(&mut self) {
        lock(&self.flights.going).remove(&self.question);
        *lock(&self.flight.landing) = Some(self.answer.take());
        self.flight.landed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    /// Lead question "q", let someone else wait for it, end it with `end`,
    /// and return what the waiting one got (`None`: to compute it alone).
    fn waited(end: impl FnOnce(Lead<'_, u32>) + Send) -> Option<u32> {
        let flights = Flights::default();
        std::thread::scope(|scope| {
            let Turn::Lead(lead) = flights.join(1, "q") else {
                panic!("the first to ask leads");
            };
            let (got, waiting) = mpsc::channel();
            let flights = &flights;
            scope.spawn(move || {
                let _ = got.send(match flights.join(1, "q") {
                    Turn::Landed(answer) => Some(answer),
                    Turn::Alone => None,
                    Turn::Lead(_) => panic!("someone is computing it already"),
                });
            });
            assert!(
                waiting.recv_timeout(Duration::from_millis(50)).is_err(),
                "it should wait"
            );
            // another epoch or question isn't held up
            assert!(matches!(flights.join(2, "q"), Turn::Lead(_)));
            assert!(matches!(flights.join(1, "other"), Turn::Lead(_)));
            let _ = scope.spawn(move || end(lead)).join();
            match waiting.recv_timeout(Duration::from_secs(20)) {
                Ok(got) => {
                    assert!(matches!(flights.join(1, "q"), Turn::Lead(_)), "it's over");
                    got
                }
                Err(error) => panic!("still waiting after it ended: {error}"),
            }
        })
    }

    #[test]
    fn who_asks_meanwhile_gets_the_same_answer() {
        assert_eq!(waited(|lead| lead.land(7)), Some(7));
    }

    #[test]
    fn an_error_or_a_panic_lets_those_waiting_go_on() {
        assert_eq!(waited(|lead| drop(lead)), None);
        assert_eq!(
            waited(|lead| {
                let _lead = lead;
                panic!("planted: the computation fails");
            }),
            None
        );
    }

    #[test]
    fn a_thread_of_the_pool_never_waits() {
        let flights = Flights::<u32>::default();
        let Turn::Lead(_lead) = flights.join(1, "q") else {
            panic!("the first to ask leads");
        };
        let alone = rayon::scope(|_| matches!(flights.join(1, "q"), Turn::Alone));
        assert!(alone);
    }
}
