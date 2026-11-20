//! `daemon.usage`: measurements on a thread of their own, shared by everyone who asked while
//! one was being taken, and a small allowance of unanswered requests per connection.
//!
//! The thread keeps measuring off the blocking pool, so a daemon whose pool is full of
//! calls still answers. A request that arrives during a measurement is answered by the next
//! one, so every answer is measured after it was asked, and concurrent askers cause at most
//! one measurement more.

use std::sync::Arc;
use std::sync::mpsc;

use crosscut_contracts::resource::{UsageMeter, UsageSample};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};

/// `daemon.usage` requests one direct connection may have unanswered; past that it is `busy`.
pub const USAGE_IN_FLIGHT: usize = 4;

/// The daemon's measuring thread. It ends when the last handle is dropped.
pub struct Measurer {
    requests: mpsc::Sender<oneshot::Sender<UsageSample>>,
}

impl Measurer {
    pub fn new(meter: Arc<dyn UsageMeter>) -> std::io::Result<Arc<Self>> {
        let (requests, received) = mpsc::channel::<oneshot::Sender<UsageSample>>();
        std::thread::Builder::new()
            .name("crosscutd-usage".into())
            .spawn(move || {
                while let Ok(first) = received.recv() {
                    let mut waiting = vec![first];
                    waiting.extend(received.try_iter());
                    // Askers that left meanwhile need no measurement.
                    waiting.retain(|answer| !answer.is_closed());
                    if waiting.is_empty() {
                        continue;
                    }
                    let sample = meter.sample();
                    for answer in waiting {
                        let _ = answer.send(sample.clone());
                    }
                }
            })?;
        Ok(Arc::new(Self { requests }))
    }
}

/// One connection's access to the measurer.
pub struct Asker {
    measurer: Arc<Measurer>,
    allowance: Arc<Semaphore>,
}

impl Asker {
    pub fn new(measurer: Arc<Measurer>) -> Self {
        Self {
            measurer,
            allowance: Arc::new(Semaphore::new(USAGE_IN_FLIGHT)),
        }
    }

    /// Queues a request, or `None` when this connection already has [`USAGE_IN_FLIGHT`]
    /// unanswered. The answer is `None` only if the measuring thread has gone.
    pub fn ask(&self) -> Option<Asked> {
        let permit = self.allowance.clone().try_acquire_owned().ok()?;
        let (answer, answered) = oneshot::channel();
        self.measurer.requests.send(answer).ok()?;
        Some(Asked {
            _permit: permit,
            answered,
        })
    }
}

/// A queued request; holds its place in the allowance until it is answered or dropped.
pub struct Asked {
    _permit: OwnedSemaphorePermit,
    answered: oneshot::Receiver<UsageSample>,
}

impl Asked {
    pub async fn answer(self) -> Option<UsageSample> {
        self.answered.await.ok()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use crosscut_contracts::resource::LifetimeUsage;

    use super::*;

    /// A meter that counts its samples, records the threads they ran on, and holds each
    /// sample until the gate opens.
    #[derive(Default)]
    struct GatedMeter {
        samples: AtomicUsize,
        threads: Mutex<Vec<String>>,
        gate: Mutex<bool>,
        started: AtomicUsize,
    }

    impl GatedMeter {
        fn open(&self) {
            *self.gate.lock().unwrap() = true;
        }

        fn wait_started(&self, count: usize) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while self.started.load(Ordering::SeqCst) < count {
                assert!(Instant::now() < deadline, "no measurement started");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    impl UsageMeter for GatedMeter {
        fn sample(&self) -> UsageSample {
            self.started.fetch_add(1, Ordering::SeqCst);
            while !*self.gate.lock().unwrap() {
                std::thread::sleep(Duration::from_millis(5));
            }
            let thread = std::thread::current().name().unwrap_or_default().to_owned();
            self.threads.lock().unwrap().push(thread);
            self.samples.fetch_add(1, Ordering::SeqCst);
            UsageSample {
                taken: Instant::now(),
                cpu_count: 1,
                processes: Vec::new(),
                lifetime: LifetimeUsage::default(),
            }
        }
    }

    #[tokio::test]
    async fn concurrent_askers_share_measurements_on_the_measuring_thread() {
        let meter = Arc::new(GatedMeter::default());
        let measurer = Measurer::new(meter.clone()).unwrap();
        let askers: Vec<Asker> = (0..3).map(|_| Asker::new(measurer.clone())).collect();
        // One measurement starts and is held...
        let first = askers[0].ask().unwrap();
        meter.wait_started(1);
        // ...while eleven more requests arrive from three connections.
        let mut asked = vec![first];
        for asker in &askers {
            for _ in 0..USAGE_IN_FLIGHT - usize::from(std::ptr::eq(asker, &askers[0])) {
                asked.push(asker.ask().unwrap());
            }
        }
        meter.open();
        for request in asked {
            assert!(request.answer().await.is_some());
        }
        // The held measurement, then one for everyone who asked during it.
        assert_eq!(meter.samples.load(Ordering::SeqCst), 2);
        let threads = meter.threads.lock().unwrap().clone();
        assert!(
            threads.iter().all(|t| t == "crosscutd-usage"),
            "{threads:?}"
        );
    }

    #[tokio::test]
    async fn a_connection_past_its_allowance_is_refused_until_one_is_answered() {
        let meter = Arc::new(GatedMeter::default());
        let measurer = Measurer::new(meter.clone()).unwrap();
        let asker = Asker::new(measurer);
        let held: Vec<Asked> = (0..USAGE_IN_FLIGHT).map(|_| asker.ask().unwrap()).collect();
        assert!(
            asker.ask().is_none(),
            "a fifth unanswered request was queued"
        );
        meter.open();
        for request in held {
            assert!(request.answer().await.is_some());
        }
        assert!(asker.ask().is_some());
    }
}
