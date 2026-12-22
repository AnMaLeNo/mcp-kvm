//! A conversation between two mcp-kvm, over any two-way stream.
//!
//! Lines of JSON. Each side says who it is, then either one may ask and answer.
//! The service of one machine talks this way to that of another, and to the
//! commands typed on its own machine.
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio::task::AbortHandle;
use tokio::time::timeout;

use crate::actions::{Action, Outcome};

/// To be raised when the messages change in a way the other side would not understand.
const VERSION: u32 = 1;
/// Longest line: a picture in base64, with room to spare.
const LONGEST: u64 = 64 << 20;
const BEAT: Duration = Duration::from_secs(15);
/// The other side is gone when nothing has come from it for this long.
const SILENCE: Duration = Duration::from_secs(45);

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Message {
    Hello {
        version: u32,
        /// None for a command, which only asks.
        machine: Option<Identity>,
    },
    Ask {
        id: u64,
        ask: Ask,
    },
    Answer {
        id: u64,
        answer: Result<Answer, String>,
    },
    /// Nobody waits for this answer any more.
    Forget {
        id: u64,
    },
    Beat,
    /// The conversation is refused, for this reason.
    Bye(String),
}

/// A machine, as its service presents itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub name: String,
    /// Drawn when the service starts: tells apart two machines that were given the same name.
    pub run: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ask {
    /// Which parts of the KVM are not plugged in.
    Missing,
    /// Carry out an action on the KVM of the machine asked.
    Perform(Action),
    /// Carry out an action on the KVM of the machine named, or of the only one that has its hardware.
    Route { machine: Option<String>, action: Action },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Answer {
    Missing(Vec<String>),
    Outcome(Outcome),
}

/// Why a question got no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// The other side says why.
    Refused(String),
    /// The conversation broke: whatever was asked may have been done.
    Broken,
}

/// Answers what the other side asks.
pub trait Answering: Send + Sync + 'static {
    fn answer(self: Arc<Self>, ask: Ask) -> impl Future<Output = Result<Answer, String>> + Send;
}

type Waiting = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Answer, String>>>>>;

/// The means to ask the other side. Clones share the conversation.
#[derive(Clone)]
pub struct Peer {
    /// The other machine, if it is one.
    pub machine: Option<Identity>,
    out: mpsc::Sender<Message>,
    waiting: Waiting,
    next: Arc<AtomicU64>,
}

impl Peer {
    pub async fn ask(&self, ask: Ask) -> Result<Answer, Failure> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (sender, answer) = oneshot::channel();
        lock(&self.waiting).insert(id, sender);
        let mut asked = Asked { peer: self, id, answered: false };
        if self.out.send(Message::Ask { id, ask }).await.is_err() {
            return Err(Failure::Broken);
        }
        let answer = answer.await;
        asked.answered = true;
        answer.map_err(|_| Failure::Broken)?.map_err(Failure::Refused)
    }

    pub fn is_open(&self) -> bool {
        !self.out.is_closed()
    }

    /// Ends the conversation, and tells the other side why.
    pub async fn dismiss(&self, why: String) {
        self.out.send(Message::Bye(why)).await.ok();
    }
}

/// A question asked. Given up before its answer, the other side is told.
struct Asked<'a> {
    peer: &'a Peer,
    id: u64,
    answered: bool,
}

impl Drop for Asked<'_> {
    fn drop(&mut self) {
        if !self.answered && lock(&self.peer.waiting).remove(&self.id).is_some() {
            self.peer.out.try_send(Message::Forget { id: self.id }).ok();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Opens the conversation. Returns the way to ask, and the conversation itself: it
/// lasts as long as that future runs, which ends with the reason.
pub async fn open<A: Answering>(
    stream: impl AsyncRead + AsyncWrite + Send + 'static,
    machine: Option<Identity>,
    answering: Arc<A>,
) -> Result<(Peer, impl Future<Output = String> + Send), String> {
    let (read, mut write) = tokio::io::split(stream);
    let mut lines = Lines(BufReader::new(read));
    let greet = async {
        send(&mut write, &Message::Hello { version: VERSION, machine }).await?;
        match lines.next().await? {
            Message::Hello { version: VERSION, machine } => Ok(machine),
            Message::Hello { .. } => Err("it runs another version of mcp-kvm: update both".to_owned()),
            _ => Err("it did not introduce itself".to_owned()),
        }
    };
    let machine = timeout(Duration::from_secs(15), greet).await.map_err(|_| "no answer".to_owned())??;

    let (out, queue) = mpsc::channel::<Message>(64);
    let peer = Peer { machine, out: out.clone(), waiting: Waiting::default(), next: Arc::default() };
    let waiting = AnswersDue(peer.waiting.clone());
    let talk = async move {
        // They go in the reverse order: nobody can ask any more when those who wait are told.
        let waiting = waiting;
        let mut queue = queue;
        // Ends when the queue does, or when the stream breaks.
        let writing = async {
            loop {
                let message = timeout(BEAT, queue.recv()).await.unwrap_or(Some(Message::Beat));
                let Some(message) = message else { return "closed".to_owned() };
                if let Err(e) = send(&mut write, &message).await {
                    return e;
                }
                if let Message::Bye(why) = message {
                    return why;
                }
            }
        };
        let reading = async {
            let mut under_way = UnderWay::default();
            loop {
                let message = match timeout(SILENCE, lines.next()).await {
                    Ok(Ok(message)) => message,
                    Ok(Err(e)) => return e,
                    Err(_) => return "it stopped answering".to_owned(),
                };
                match message {
                    Message::Ask { id, ask } => {
                        under_way.0.retain(|_, task| !task.is_finished());
                        let (answering, out) = (answering.clone(), out.clone());
                        let task = tokio::spawn(async move {
                            let answer = answering.answer(ask).await;
                            out.send(Message::Answer { id, answer }).await.ok();
                        });
                        under_way.0.insert(id, task.abort_handle());
                    }
                    Message::Answer { id, answer } => {
                        if let Some(sender) = lock(&waiting.0).remove(&id) {
                            sender.send(answer).ok();
                        }
                    }
                    Message::Forget { id } => {
                        if let Some(task) = under_way.0.remove(&id) {
                            task.abort();
                        }
                    }
                    Message::Bye(why) => return why,
                    Message::Beat | Message::Hello { .. } => {}
                }
            }
        };
        tokio::select! {
            end = writing => end,
            end = reading => end,
        }
    };
    Ok((peer, talk))
}

/// The answers expected from the other side. Once the conversation has ended, whoever still waits learns that none will
/// come.
struct AnswersDue(Waiting);

impl Drop for AnswersDue {
    fn drop(&mut self) {
        lock(&self.0).clear();
    }
}

/// The questions of the other side being answered. Nobody is there for the answers once the conversation has ended:
/// what has not begun by then is not to be done.
#[derive(Default)]
struct UnderWay(HashMap<u64, AbortHandle>);

impl Drop for UnderWay {
    fn drop(&mut self) {
        for task in self.0.values() {
            task.abort();
        }
    }
}

async fn send(write: &mut (impl AsyncWrite + Unpin), message: &Message) -> Result<(), String> {
    let mut line = serde_json::to_vec(message).map_err(|e| e.to_string())?;
    line.push(b'\n');
    write.write_all(&line).await.map_err(|e| e.to_string())?;
    write.flush().await.map_err(|e| e.to_string())
}

struct Lines<R>(BufReader<R>);

impl<R: AsyncRead + Unpin> Lines<R> {
    async fn next(&mut self) -> Result<Message, String> {
        let mut line = Vec::new();
        let read = (&mut self.0).take(LONGEST).read_until(b'\n', &mut line).await.map_err(|e| e.to_string())?;
        if read == 0 || !line.ends_with(b"\n") {
            return Err("the connection was closed".into());
        }
        serde_json::from_slice(&line).map_err(|e| format!("it said something unexpected: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::Notify;

    /// Answers with its name; `Perform` waits for ever.
    struct Echo {
        name: &'static str,
        dropped: Arc<Notify>,
    }

    impl Answering for Echo {
        async fn answer(self: Arc<Self>, ask: Ask) -> Result<Answer, String> {
            struct Tell(Arc<Notify>);
            impl Drop for Tell {
                fn drop(&mut self) {
                    self.0.notify_one();
                }
            }
            match ask {
                Ask::Missing => Ok(Answer::Missing(vec![self.name.into()])),
                Ask::Route { .. } => Err("no".into()),
                Ask::Perform(_) => {
                    let _tell = Tell(self.dropped.clone());
                    std::future::pending().await
                }
            }
        }
    }

    async fn pair() -> (Peer, Peer, Arc<Notify>) {
        let (left, right) = tokio::io::duplex(1000);
        let dropped = Arc::new(Notify::new());
        let echo = |name| Arc::new(Echo { name, dropped: dropped.clone() });
        let machine = Identity { name: "a".into(), run: 1 };
        let (a, b) = tokio::join!(open(left, Some(machine), echo("a")), open(right, None, echo("b")));
        let ((to_b, talk_a), (to_a, talk_b)) = (a.unwrap(), b.unwrap());
        tokio::spawn(talk_a);
        tokio::spawn(talk_b);
        (to_a, to_b, dropped)
    }

    #[tokio::test]
    async fn both_sides_may_ask() {
        let (to_a, to_b, _) = pair().await;
        assert_eq!((to_a.machine.as_ref().map(|a| a.name.as_str()), &to_b.machine), (Some("a"), &None));
        let (from_a, from_b) = tokio::join!(to_a.ask(Ask::Missing), to_b.ask(Ask::Missing));
        assert!(matches!(from_a, Ok(Answer::Missing(who)) if who == ["a"]));
        assert!(matches!(from_b, Ok(Answer::Missing(who)) if who == ["b"]));
        let refused = to_a.ask(Ask::Route { machine: None, action: Action::Status }).await;
        assert_eq!(refused.err(), Some(Failure::Refused("no".into())));
    }

    #[tokio::test]
    async fn a_question_given_up_is_given_up_there_too() {
        let (to_a, _to_b, dropped) = pair().await;
        let asked = to_a.ask(Ask::Perform(Action::Status));
        assert!(timeout(Duration::from_millis(50), asked).await.is_err());
        timeout(Duration::from_secs(2), dropped.notified()).await.expect("the other side drops it");
        assert!(to_a.ask(Ask::Missing).await.is_ok(), "the conversation goes on");
    }

    #[tokio::test]
    async fn what_nobody_waits_for_any_more_is_not_done() {
        let (left, right) = tokio::io::duplex(1000);
        let dropped = Arc::new(Notify::new());
        let echo = Arc::new(Echo { name: "a", dropped: dropped.clone() });
        let (a, b) = tokio::join!(open(left, None, echo.clone()), open(right, None, echo));
        let ((to_b, talk_a), (_to_a, talk_b)) = (a.unwrap(), b.unwrap());
        let this_side = tokio::spawn(talk_a);
        tokio::spawn(talk_b);
        let asked = tokio::spawn(async move { to_b.ask(Ask::Perform(Action::Status)).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        // The terminal is closed, or the link breaks.
        this_side.abort();
        timeout(Duration::from_secs(2), dropped.notified()).await.expect("the other side drops it");
        assert_eq!(asked.await.unwrap().err(), Some(Failure::Broken));
    }

    #[tokio::test]
    async fn a_refusal_says_why() {
        let (left, right) = tokio::io::duplex(1000);
        let echo = Arc::new(Echo { name: "a", dropped: Arc::default() });
        let (a, b) = tokio::join!(open(left, None, echo.clone()), open(right, None, echo));
        let ((to_b, talk_a), (_to_a, talk_b)) = (a.unwrap(), b.unwrap());
        to_b.dismiss("not you".into()).await;
        assert_eq!(tokio::join!(talk_a, talk_b), ("not you".into(), "not you".into()));
    }

    #[tokio::test]
    async fn a_break_is_told_to_those_who_wait() {
        let (left, right) = tokio::io::duplex(1000);
        let echo = Arc::new(Echo { name: "a", dropped: Arc::default() });
        let (a, b) = tokio::join!(open(left, None, echo.clone()), open(right, None, echo));
        let ((to_b, talk_a), (_, talk_b)) = (a.unwrap(), b.unwrap());
        tokio::spawn(talk_a);
        let other_side = tokio::spawn(talk_b);
        let asked = tokio::spawn({
            let to_b = to_b.clone();
            async move { to_b.ask(Ask::Perform(Action::Status)).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        other_side.abort();
        assert_eq!(asked.await.unwrap().err(), Some(Failure::Broken));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(to_b.ask(Ask::Missing).await.err(), Some(Failure::Broken));
        assert!(!to_b.is_open());
    }
}
