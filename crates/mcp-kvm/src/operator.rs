//! One action at a time on the target.
//!
//! A thread owns the board, the dongle and what is known of the target. An action
//! that has begun goes to its end, whether or not the client still listens: cut
//! in the middle, it would leave a button held, and let the next one mix its keys
//! with it.
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use tokio::sync::oneshot;

use crate::actions::{Action, Outcome};
use crate::capture::{self, Camera, Source};
use crate::hands::Stop;
use crate::kvm::Kvm;
use crate::link::{Board, LinkSpec};
use crate::settings::Settings;
use crate::{Error, Result};

struct Job {
    action: Action,
    reply: oneshot::Sender<Result<Outcome>>,
}

pub struct Operator {
    jobs: Mutex<Option<mpsc::Sender<Job>>>,
    link: LinkSpec,
    camera: Camera,
    stop: Stop,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Operator {
    pub fn start(settings: &Settings) -> Arc<Self> {
        let size = settings.capture_size;
        Self::with_source(settings, capture::dongle(&settings.capture_device, size.width, size.height))
    }

    /// The same, with a screen that comes from elsewhere than a dongle.
    pub fn with_source(settings: &Settings, source: Box<dyn Source>) -> Arc<Self> {
        let (jobs, queue) = mpsc::channel::<Job>();
        let (camera, stop) = (Camera::new(source), Stop::default());
        let mut kvm = Kvm::new(Board::new(settings.link.open()), camera.clone(), settings, stop.clone());
        let thread = std::thread::spawn(move || {
            kvm.arrive();
            for Job { action, reply } in queue {
                if reply.is_closed() {
                    continue;
                }
                let result = catch_unwind(AssertUnwindSafe(|| kvm.perform(action, &|| reply.is_closed())));
                let result = result.unwrap_or_else(|_| {
                    kvm.leave();
                    Err(Error::Board(
                        "internal error, detailed in the server's log; nothing is held on the target".into(),
                    ))
                });
                reply.send(result).ok();
            }
            kvm.leave();
        });
        Arc::new(Self {
            jobs: Mutex::new(Some(jobs)),
            link: settings.link.clone(),
            camera,
            stop,
            thread: Mutex::new(Some(thread)),
        })
    }

    /// Carries out the action once those before it are done.
    pub async fn perform(&self, action: Action) -> Result<Outcome> {
        let (reply, result) = oneshot::channel();
        let sent = {
            let jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            jobs.as_ref().is_some_and(|jobs| jobs.send(Job { action, reply }).is_ok())
        };
        if !sent {
            return Err(Error::Stopping);
        }
        result.await.unwrap_or(Err(Error::Stopping))
    }

    /// The parts not plugged into this computer. Uses neither, so that it can be
    /// asked during an action.
    pub async fn missing(&self) -> Vec<String> {
        let (link, camera) = (self.link.clone(), self.camera.clone());
        let look = move || {
            let parts = [("board", link.is_present()), ("capture dongle", camera.is_present())];
            parts.into_iter().filter(|(_, present)| !present).map(|(name, _)| name.to_owned()).collect()
        };
        tokio::task::spawn_blocking(look).await.unwrap_or_default()
    }

    /// Cuts short what is under way, lets go of everything on the target, and ends.
    pub async fn leave(&self) {
        self.stop.now();
        self.jobs.lock().unwrap_or_else(|e| e.into_inner()).take();
        let thread = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(thread) = thread {
            let end = tokio::task::spawn_blocking(move || thread.join().ok());
            tokio::time::timeout(Duration::from_secs(10), end).await.ok();
        }
    }
}
