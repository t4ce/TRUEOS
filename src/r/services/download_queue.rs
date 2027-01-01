//! Volatile, bounded work ownership for the independent Hull download VM.
extern crate alloc;
use alloc::{collections::VecDeque, vec::Vec};

pub const CAPACITY: usize = 128;
pub const IDLE_LINGER_MS: u64 = 4_000;
pub const MAX_FRAME: usize = 4096 + 1 + 512;
pub const MAX_RECEIVED_BODY: usize = 4 * 1024 * 1024;
pub const MAX_RECEIVED_FRAME: usize = MAX_FRAME + 1 + MAX_RECEIVED_BODY;
pub const MAX_FETCH_URL: usize = 4096;
pub const MAX_FETCH_REFERRER: usize = 4096;
pub const MAX_FETCH_REQUEST_BODY: usize = 1024 * 1024;
pub const MAX_FETCH_REQUEST: usize = 18 + MAX_FETCH_URL + MAX_FETCH_REFERRER + MAX_FETCH_REQUEST_BODY;
pub const MAX_FETCH_RESPONSE_BODY: usize = 4 * 1024 * 1024;
pub const MAX_REPLY_URL: usize = 65_535;
pub const MAX_REPLY_METADATA: usize = 18 + MAX_REPLY_URL + 1024;
pub const MAX_REPLY: usize = MAX_REPLY_METADATA + MAX_FETCH_RESPONSE_BODY;
pub const MAX_REPLIES: usize = 32;
pub const MAX_REPLY_BYTES: usize = 32 * 1024 * 1024;
pub const REPLY_TTL_MS: u64 = 10_000;
pub const MAX_SERVICE_FRAME: usize = if MAX_RECEIVED_FRAME > MAX_REPLY { MAX_RECEIVED_FRAME } else { MAX_REPLY };
const MAX_QUEUED_BYTES: usize = 16 * 1024 * 1024;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Download,
    Received,
    Fetch,
}
#[derive(Clone, Copy, Debug)]
struct FetchBinding {
    owner: u32,
    run: u64,
    token: u64,
}
#[derive(Clone, Debug)]
pub struct Job {
    pub id: u64,
    pub payload: Vec<u8>,
    kind: Kind,
    fetch: Option<FetchBinding>,
}
#[derive(Debug, PartialEq)]
pub enum Next {
    Job(Vec<u8>),
    Wait,
    Drained,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReplyError {
    Full,
    Invalid,
}
pub struct Queue {
    pending: VecDeque<Job>,
    active: VecDeque<Job>,
    generation: u64,
    sequence: u64,
    running: bool,
    owner: Option<(u32, u64)>,
    idle_since_ms: Option<u64>,
    replies: VecDeque<Reply>,
    reply_bytes: usize,
}
#[derive(Clone, Debug)]
struct Reply {
    binding: FetchBinding,
    bytes: Vec<u8>,
    created_ms: u64,
}
impl Queue {
    pub const fn new() -> Self {
        Self {
            pending: VecDeque::new(),
            active: VecDeque::new(),
            generation: 0,
            sequence: 0,
            running: false,
            owner: None,
            idle_since_ms: None,
            replies: VecDeque::new(),
            reply_bytes: 0,
        }
    }
    pub fn submit(&mut self, payload: &[u8]) -> Result<u64, ()> {
        self.admit(payload, Kind::Download)
    }
    pub fn submit_received(&mut self, payload: &[u8]) -> Result<u64, ()> {
        self.admit(payload, Kind::Received)
    }
    pub fn submit_fetch(&mut self, payload: &[u8], owner: u32, run: u64) -> Result<u64, ()> {
        let token = fetch_token(payload).ok_or(())?;
        self.admit_fetch(
            payload,
            FetchBinding { owner, run, token },
        )
    }
    fn admit(&mut self, payload: &[u8], kind: Kind) -> Result<u64, ()> {
        let valid = match kind {
            Kind::Received => valid_received(payload),
            Kind::Download => valid_submission(payload),
            Kind::Fetch => valid_fetch(payload),
        };
        let held: usize = self
            .pending
            .iter()
            .chain(&self.active)
            .map(|job| job.payload.len())
            .sum();
        if !valid
            || self.pending.len() + self.active.len() >= CAPACITY
            || payload.len() > MAX_QUEUED_BYTES.saturating_sub(held)
        {
            return Err(());
        }
        self.sequence = self.sequence.checked_add(1).ok_or(())?;
        let id = self.sequence;
        self.idle_since_ms = None;
        self.pending.push_back(Job {
            id,
            payload: payload.to_vec(),
            kind,
            fetch: None,
        });
        Ok(id)
    }
    fn admit_fetch(&mut self, payload: &[u8], binding: FetchBinding) -> Result<u64, ()> {
        let held: usize = self
            .pending
            .iter()
            .chain(&self.active)
            .map(|job| job.payload.len())
            .sum();
        if !valid_fetch(payload)
            || self.pending.len() + self.active.len() >= CAPACITY
            || payload.len() > MAX_QUEUED_BYTES.saturating_sub(held)
        {
            return Err(());
        }
        self.sequence = self.sequence.checked_add(1).ok_or(())?;
        let id = self.sequence;
        self.idle_since_ms = None;
        self.pending.push_back(Job {
            id,
            payload: payload.to_vec(),
            kind: Kind::Fetch,
            fetch: Some(binding),
        });
        Ok(id)
    }
    pub fn cancel_pending(&mut self, id: u64) {
        self.pending.retain(|job| job.id != id);
    }
    pub fn begin(&mut self) -> Option<u64> {
        if self.running || self.pending.is_empty() {
            return None;
        }
        self.generation = self.generation.checked_add(1)?;
        self.running = true;
        self.owner = None;
        self.idle_since_ms = None;
        Some(self.generation)
    }
    pub fn started(&mut self, generation: u64, owner: u32, run: u64) {
        if self.running && generation == self.generation {
            self.owner = Some((owner, run));
        }
    }
    pub fn failed(&mut self, generation: u64) -> bool {
        if !self.running || generation != self.generation {
            return false;
        }
        while let Some(job) = self.active.pop_back() {
            self.pending.push_front(job);
        }
        self.running = false;
        self.owner = None;
        self.idle_since_ms = None;
        !self.pending.is_empty()
    }

    /// Retire a running generation whose worker owner was never bound. This
    /// happens when the launch observer did not publish `started`, for example
    /// a worker VM that was admitted but never reached its first guest poll.
    pub fn recover_unowned(&mut self) -> bool {
        if !self.running || self.owner.is_some() {
            return false;
        }
        while let Some(job) = self.active.pop_back() {
            self.pending.push_front(job);
        }
        self.running = false;
        self.owner = None;
        self.idle_since_ms = None;
        true
    }
    fn authorize(&self, generation: u64, owner: u32, run: u64) -> Result<bool, ()> {
        if !self.running || generation != self.generation {
            return Err(());
        }
        match self.owner {
            None => Ok(false),
            Some(expected) if expected == (owner, run) => Ok(true),
            _ => Err(()),
        }
    }
    pub fn next(&mut self, generation: u64, owner: u32, run: u64) -> Result<Next, ()> {
        self.next_at(generation, owner, run, 0, 0)
    }
    pub fn next_at(
        &mut self,
        generation: u64,
        owner: u32,
        run: u64,
        now_ms: u64,
        linger_ms: u64,
    ) -> Result<Next, ()> {
        if !self.authorize(generation, owner, run)? {
            return Ok(Next::Wait);
        }
        if self.active.len() >= 32 {
            return Ok(Next::Wait);
        }
        if let Some(job) = self.pending.pop_front() {
            self.idle_since_ms = None;
            let mut bytes = Vec::with_capacity(9 + job.payload.len());
            bytes.push(match job.kind {
                Kind::Download => b'J',
                Kind::Received => b'P',
                Kind::Fetch => b'F',
            });
            bytes.extend_from_slice(&job.id.to_le_bytes());
            bytes.extend_from_slice(&job.payload);
            self.active.push_back(job);
            return Ok(Next::Job(bytes));
        }
        if !self.active.is_empty() {
            self.idle_since_ms = None;
            return Ok(Next::Wait);
        }
        if linger_ms > 0 {
            let since = *self.idle_since_ms.get_or_insert(now_ms);
            if now_ms.saturating_sub(since) < linger_ms {
                return Ok(Next::Wait);
            }
        }
        // Admission and this transition share the same lock: a late submit
        // either joins this generation or elects its successor.
        self.running = false;
        self.owner = None;
        self.idle_since_ms = None;
        self.replies.clear();
        self.reply_bytes = 0;
        Ok(Next::Drained)
    }
    pub fn done(&mut self, generation: u64, owner: u32, run: u64, id: u64) -> Result<(), ()> {
        if !self.authorize(generation, owner, run)? {
            return Err(());
        }
        let index = self.active.iter().position(|job| job.id == id).ok_or(())?;
        self.active.remove(index);
        self.idle_since_ms = None;
        Ok(())
    }
    /// Publish the worker's in-memory result for one active fetch job.
    pub fn put_reply(
        &mut self,
        generation: u64,
        owner: u32,
        run: u64,
        id: u64,
        bytes: &[u8],
        now_ms: u64,
    ) -> Result<(), ReplyError> {
        if self.authorize(generation, owner, run).ok() != Some(true) || !valid_reply(bytes) {
            return Err(ReplyError::Invalid);
        }
        let binding = self
            .active
            .iter()
            .find(|job| job.id == id && job.kind == Kind::Fetch)
            .and_then(|job| job.fetch)
            .ok_or(ReplyError::Invalid)?;
        self.prune_replies(now_ms);
        if self.replies.iter().any(|reply| reply.binding.token == binding.token && reply.binding.owner == binding.owner && reply.binding.run == binding.run) {
            return Ok(());
        }
        if self.replies.len() >= MAX_REPLIES
            || bytes.len() > MAX_REPLY_BYTES.saturating_sub(self.reply_bytes)
        {
            return Err(ReplyError::Full);
        }
        self.reply_bytes += bytes.len();
        self.replies.push_back(Reply {
            binding,
            bytes: bytes.to_vec(),
            created_ms: now_ms,
        });
        self.idle_since_ms = None;
        Ok(())
    }

    /// Poll one Hull-generated reply token within its exact VM run.
    pub fn take_reply(&mut self, owner: u32, run: u64, token: u64, now_ms: u64) -> Result<Option<Vec<u8>>, ()> {
        self.prune_replies(now_ms);
        if let Some(index) = self.replies.iter().position(|reply| {
            reply.binding.owner == owner
                && reply.binding.run == run
                && reply.binding.token == token
        }) {
            let reply = self.replies.remove(index).ok_or(())?;
            self.reply_bytes = self.reply_bytes.saturating_sub(reply.bytes.len());
            return Ok(Some(reply.bytes));
        }
        let pending = self
            .pending
            .iter()
            .chain(&self.active)
            .any(|job| {
                job.kind == Kind::Fetch
                    && job.fetch.is_some_and(|binding| {
                        binding.owner == owner && binding.run == run && binding.token == token
                    })
            });
        pending.then_some(None).ok_or(())
    }
    fn prune_replies(&mut self, now_ms: u64) {
        self.replies.retain(|reply| {
            let keep = now_ms.saturating_sub(reply.created_ms) < REPLY_TTL_MS;
            if !keep {
                self.reply_bytes = self.reply_bytes.saturating_sub(reply.bytes.len());
            }
            keep
        });
    }
}
pub fn fetch_token(bytes: &[u8]) -> Option<u64> {
    valid_fetch(bytes).then(|| u64::from_le_bytes(bytes[..8].try_into().unwrap()))
}
pub fn valid_fetch(bytes: &[u8]) -> bool {
    if bytes.len() < 18 || bytes.len() > MAX_FETCH_REQUEST {
        return false;
    }
    let token = u64::from_le_bytes(bytes[..8].try_into().unwrap());
    let method = bytes[8];
    let document = match bytes[9] {
        0 => false,
        1 => true,
        _ => return false,
    };
    let url_len = usize::from(u16::from_le_bytes(bytes[10..12].try_into().unwrap()));
    let referrer_len = usize::from(u16::from_le_bytes(bytes[12..14].try_into().unwrap()));
    let body_len = u32::from_le_bytes(bytes[14..18].try_into().unwrap()) as usize;
    if token == 0
        || !matches!(method, 1 | 2)
        || (document && method != 1)
        || url_len == 0
        || url_len > MAX_FETCH_URL
        || referrer_len > MAX_FETCH_REFERRER
        || body_len > MAX_FETCH_REQUEST_BODY
        || (method == 1 && body_len != 0)
        || (method == 2 && body_len == 0)
        || bytes.len() != 18 + url_len + referrer_len + body_len
    {
        return false;
    }
    let url = &bytes[18..18 + url_len];
    let referrer = &bytes[18 + url_len..18 + url_len + referrer_len];
    valid_http_url(url)
        && (referrer.is_empty() || valid_http_url(referrer))
}

fn valid_http_url(bytes: &[u8]) -> bool {
    let Ok(url) = core::str::from_utf8(bytes) else {
        return false;
    };
    let Some(authority) = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://")) else {
        return false;
    };
    !authority.is_empty()
        && !authority.starts_with('/')
        && !authority.contains('@')
        && !url.chars().any(|ch| ch.is_control() || ch.is_whitespace())
}

pub fn valid_reply(bytes: &[u8]) -> bool {
    if bytes.len() < 18 || bytes.len() > MAX_REPLY || &bytes[..4] != b"HFR1" || bytes[5] != 0 {
        return false;
    }
    let kind = bytes[4];
    let url_len = usize::from(u16::from_le_bytes(bytes[6..8].try_into().unwrap()));
    let content_type_len = usize::from(u16::from_le_bytes(bytes[8..10].try_into().unwrap()));
    let body_len = u32::from_le_bytes(bytes[10..14].try_into().unwrap()) as usize;
    let status = i32::from_le_bytes(bytes[14..18].try_into().unwrap());
    let expected = 18usize.checked_add(url_len).and_then(|n| n.checked_add(content_type_len)).and_then(|n| n.checked_add(body_len));
    if expected != Some(bytes.len()) || body_len > MAX_FETCH_RESPONSE_BODY || url_len > MAX_REPLY_URL || content_type_len > 1024 {
        return false;
    }
    match kind {
        0 => url_len == 0 && content_type_len == 0 && body_len == 0 && status < 0,
        1 => {
            let url = &bytes[18..18 + url_len];
            let content_type = &bytes[18 + url_len..18 + url_len + content_type_len];
            (100..=999).contains(&status)
                && valid_http_url(url)
                && core::str::from_utf8(content_type).is_ok_and(|value| {
                    !value.chars().any(|ch| ch == '\r' || ch == '\n' || ch == '\0')
                })
        }
        _ => false,
    }
}
pub fn valid_received(bytes: &[u8]) -> bool {
    if bytes.len() > MAX_RECEIVED_FRAME {
        return false;
    }
    let mut parts = bytes.splitn(3, |byte| *byte == 0);
    let (Some(url), Some(hint), Some(body)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    if body.len() > MAX_RECEIVED_BODY {
        return false;
    }
    let mut metadata = Vec::with_capacity(url.len() + 1 + hint.len());
    metadata.extend_from_slice(url);
    metadata.push(0);
    metadata.extend_from_slice(hint);
    valid_submission(&metadata)
}
pub fn valid_submission(bytes: &[u8]) -> bool {
    if bytes.len() > MAX_FRAME {
        return false;
    }
    let Some(split) = bytes.iter().position(|&b| b == 0) else {
        return false;
    };
    if split == 0 || split > 4096 || bytes.len() - split - 1 > 512 {
        return false;
    }
    let Ok(url) = core::str::from_utf8(&bytes[..split]) else {
        return false;
    };
    let Some(authority) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return false;
    };
    !authority.is_empty()
        && !authority.starts_with('/')
        && !url.chars().any(|ch| ch.is_control() || ch.is_whitespace())
        && core::str::from_utf8(&bytes[split + 1..])
            .is_ok_and(|hint| !hint.chars().any(char::is_control))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn payload(n: usize) -> Vec<u8> {
        alloc::format!("https://example.test/{n}\0name").into_bytes()
    }
    fn worker(q: &mut Queue) -> u64 {
        let generation = q.begin().unwrap();
        q.started(generation, 7, 9);
        generation
    }
    fn job_id(next: Next) -> u64 {
        let Next::Job(bytes) = next else {
            panic!("expected job")
        };
        u64::from_le_bytes(bytes[1..9].try_into().unwrap())
    }
    fn fetch(token: u64, url: &str, referrer: &str, body: &[u8]) -> Vec<u8> {
        let method = if body.is_empty() { 1 } else { 2 };
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&token.to_le_bytes());
        bytes.push(method);
        bytes.push(0);
        bytes.extend_from_slice(&(url.len() as u16).to_le_bytes());
        bytes.extend_from_slice(&(referrer.len() as u16).to_le_bytes());
        bytes.extend_from_slice(&(body.len() as u32).to_le_bytes());
        bytes.extend_from_slice(url.as_bytes());
        bytes.extend_from_slice(referrer.as_bytes());
        bytes.extend_from_slice(body);
        bytes
    }
    fn reply(body: &[u8]) -> Vec<u8> {
        let url = b"https://fixture.test/final";
        let content_type = b"text/plain";
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"HFR1\x01\0");
        bytes.extend_from_slice(&(url.len() as u16).to_le_bytes());
        bytes.extend_from_slice(&(content_type.len() as u16).to_le_bytes());
        bytes.extend_from_slice(&(body.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&200i32.to_le_bytes());
        bytes.extend_from_slice(url);
        bytes.extend_from_slice(content_type);
        bytes.extend_from_slice(body);
        bytes
    }
    #[test]
    fn arrivals_join_active_generation_and_retire_only_after_ack() {
        let mut q = Queue::new();
        let a = q.submit(&payload(1)).unwrap();
        let g = worker(&mut q);
        assert_eq!(job_id(q.next(g, 7, 9).unwrap()), a);
        assert_eq!(q.next(g, 7, 9), Ok(Next::Wait));
        let b = q.submit(&payload(2)).unwrap();
        assert_eq!(q.begin(), None);
        assert_eq!(job_id(q.next(g, 7, 9).unwrap()), b);
        q.done(g, 7, 9, a).unwrap();
        assert_eq!(q.next(g, 7, 9), Ok(Next::Wait));
        q.done(g, 7, 9, b).unwrap();
        assert_eq!(q.next(g, 7, 9), Ok(Next::Drained));
        q.submit(&payload(3)).unwrap();
        let new = worker(&mut q);
        assert_ne!(g, new);
        assert!(q.next(g, 7, 9).is_err());
        assert!(!q.failed(g));
        assert!(matches!(q.next(new, 7, 9), Ok(Next::Job(_))));
    }
    #[test]
    fn unowned_running_generation_can_be_recovered_and_readmitted() {
        let mut q = Queue::new();
        let id = q.submit(&payload(1)).unwrap();
        let stale = q.begin().unwrap();
        assert!(q.recover_unowned());
        assert!(!q.running);
        let generation = q.begin().unwrap();
        assert_ne!(stale, generation);
        q.started(generation, 7, 9);
        assert_eq!(job_id(q.next(generation, 7, 9).unwrap()), id);
    }
    #[test]
    fn warm_worker_lingers_for_burst_window_before_draining() {
        let mut q = Queue::new();
        let a = q.submit(&payload(1)).unwrap();
        let g = worker(&mut q);
        assert_eq!(job_id(q.next_at(g, 7, 9, 1_000, IDLE_LINGER_MS).unwrap()), a);
        q.done(g, 7, 9, a).unwrap();
        // Empty queue stays warm within the 4s linger window.
        assert_eq!(q.next_at(g, 7, 9, 1_050, IDLE_LINGER_MS), Ok(Next::Wait));
        assert_eq!(q.next_at(g, 7, 9, 4_999, IDLE_LINGER_MS), Ok(Next::Wait));
        // A burst arrival reuses the warm generation without re-launching.
        let b = q.submit(&payload(2)).unwrap();
        assert_eq!(q.begin(), None);
        assert_eq!(job_id(q.next_at(g, 7, 9, 5_000, IDLE_LINGER_MS).unwrap()), b);
        q.done(g, 7, 9, b).unwrap();
        // Linger timer resets after the burst job completes.
        assert_eq!(q.next_at(g, 7, 9, 5_100, IDLE_LINGER_MS), Ok(Next::Wait));
        assert_eq!(q.next_at(g, 7, 9, 9_099, IDLE_LINGER_MS), Ok(Next::Wait));
        assert_eq!(q.next_at(g, 7, 9, 9_100, IDLE_LINGER_MS), Ok(Next::Drained));
    }
    #[test]
    fn fetch_jobs_reply_to_the_exact_submitting_run_and_retire_with_the_generation() {
        let mut q = Queue::new();
        let payload = fetch(41, "https://fixture.test/a", "https://fixture.test/", b"{}\n");
        let id = q.submit_fetch(&payload, 7, 9).unwrap();
        let generation = worker(&mut q);
        let Next::Job(frame) = q.next(generation, 7, 9).unwrap() else {
            panic!("expected fetch job")
        };
        assert_eq!(frame[0], b'F');
        assert_eq!(q.take_reply(7, 9, 41, 10), Ok(None));
        assert!(q.put_reply(generation, 8, 9, id, &reply(b"hello"), 10).is_err());
        q.started(generation, 3, 4);
        assert_eq!(q.put_reply(generation, 3, 4, id, &reply(b"hello"), 10), Ok(()));
        assert_eq!(q.put_reply(generation, 3, 4, id, &reply(b"hello"), 10), Ok(()));
        assert_eq!(q.take_reply(8, 9, 41, 10), Err(()));
        assert_eq!(q.take_reply(7, 9, 41, 10), Ok(Some(reply(b"hello"))));
        q.done(generation, 3, 4, id).unwrap();
        assert_eq!(q.next_at(generation, 3, 4, 10, IDLE_LINGER_MS), Ok(Next::Wait));
        assert_eq!(q.next_at(generation, 3, 4, 4_011, IDLE_LINGER_MS), Ok(Next::Drained));
    }
    #[test]
    fn crash_requeues_unfinished_work_and_rejects_old_run() {
        let mut q = Queue::new();
        let a = q.submit(&payload(1)).unwrap();
        let b = q.submit(&payload(2)).unwrap();
        let g = worker(&mut q);
        q.next(g, 7, 9).unwrap();
        q.next(g, 7, 9).unwrap();
        q.done(g, 7, 9, a).unwrap();
        assert!(q.failed(g));
        let new = worker(&mut q);
        assert!(q.done(g, 7, 9, b).is_err());
        assert!(q.next(new, 7, 10).is_err());
        assert_eq!(job_id(q.next(new, 7, 9).unwrap()), b);
        q.done(new, 7, 9, b).unwrap();
        assert!(q.done(new, 7, 9, b).is_err());
    }
    #[test]
    fn bounded_outstanding_and_active_work() {
        let mut q = Queue::new();
        for n in 0..CAPACITY {
            q.submit(&payload(n)).unwrap();
        }
        assert!(q.submit(&payload(CAPACITY)).is_err());
        let g = worker(&mut q);
        let first = job_id(q.next(g, 7, 9).unwrap());
        for _ in 1..32 {
            q.next(g, 7, 9).unwrap();
        }
        assert_eq!(q.next(g, 7, 9), Ok(Next::Wait));
        q.done(g, 7, 9, first).unwrap();
        q.submit(&payload(CAPACITY)).unwrap();
        assert!(matches!(q.next(g, 7, 9), Ok(Next::Job(_))));
    }
    #[test]
    fn submission_racing_retirement_never_strands_accepted_work() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};
        let queue = Arc::new(Mutex::new(Queue::new()));
        let finished = Arc::new(AtomicBool::new(false));
        let producer_queue = queue.clone();
        let producer_finished = finished.clone();
        let producer = std::thread::spawn(move || {
            for n in 0..1000 {
                loop {
                    if producer_queue.lock().unwrap().submit(&payload(n)).is_ok() {
                        break;
                    }
                    std::thread::yield_now();
                }
                std::thread::yield_now();
            }
            producer_finished.store(true, Ordering::Release);
        });
        let mut completed = alloc::collections::BTreeSet::new();
        loop {
            let mut q = queue.lock().unwrap();
            if let Some(g) = q.begin() {
                q.started(g, 7, 9);
            }
            if q.running {
                let g = q.generation;
                match q.next(g, 7, 9).unwrap() {
                    Next::Job(bytes) => {
                        let id = u64::from_le_bytes(bytes[1..9].try_into().unwrap());
                        assert!(completed.insert(id));
                        q.done(g, 7, 9, id).unwrap();
                    }
                    Next::Wait | Next::Drained => {}
                }
            } else if finished.load(Ordering::Acquire) && q.pending.is_empty() {
                break;
            }
            drop(q);
            std::thread::yield_now();
        }
        producer.join().unwrap();
        assert_eq!(completed.len(), 1000);
    }
    #[test]
    fn received_bytes_survive_crash_and_have_a_total_memory_bound() {
        let mut q = Queue::new();
        let mut payload = payload(1);
        payload.push(0);
        payload.extend_from_slice(&alloc::vec![0u8;MAX_RECEIVED_BODY]);
        let id = q.submit_received(&payload).unwrap();
        let g = worker(&mut q);
        let Next::Job(frame) = q.next(g, 7, 9).unwrap() else {
            panic!()
        };
        assert_eq!(frame[0], b'P');
        assert_eq!(&frame[9..], payload);
        assert!(q.failed(g));
        let g = worker(&mut q);
        let Next::Job(frame) = q.next(g, 7, 9).unwrap() else {
            panic!()
        };
        assert_eq!(&frame[9..], payload);
        q.submit_received(&payload).unwrap();
        q.submit_received(&payload).unwrap();
        assert!(q.submit_received(&payload).is_err());
        q.done(g, 7, 9, id).unwrap();
        q.submit_received(&payload).unwrap();
        assert!(q.submit(&payload).is_err());
    }
    #[test]
    fn rejects_bad_frames_and_startup_claim_is_not_lost() {
        for bytes in [
            &b"file:///etc/passwd\0"[..],
            b"https://x\nfoo\0",
            b"https://x\0a\0b",
            b"https://\0",
            b"https://x",
        ] {
            assert!(!valid_submission(bytes));
        }
        let mut q = Queue::new();
        q.submit(&payload(1)).unwrap();
        let g = q.begin().unwrap();
        assert_eq!(q.next(g, 7, 9), Ok(Next::Wait));
        q.started(g, 7, 9);
        assert!(q.next(g, 8, 9).is_err());
        assert!(matches!(q.next(g, 7, 9), Ok(Next::Job(_))));
    }
}
