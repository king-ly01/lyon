use crate::{Result, platform};
use std::{
    io::Read,
    sync::{Arc, Mutex, atomic::{AtomicUsize, Ordering as AtomicOrdering}},
    time::{Duration, Instant},
};
use tokio::sync::Notify;

#[cfg(target_os = "linux")]
fn low_memory() -> bool {
    let available = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|text| {
            text.lines().find_map(|line| {
                line.strip_prefix("MemAvailable:")?
                    .split_whitespace()
                    .next()?
                    .parse::<u64>()
                    .ok()
            })
        });
    if available.is_some_and(|kb| kb < 512 * 1024) {
        return true;
    }
    let read = |path| {
        std::fs::read_to_string(path)
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()
    };
    match (
        read("/sys/fs/cgroup/memory.max"),
        read("/sys/fs/cgroup/memory.current"),
    ) {
        (Some(max), Some(used)) => max.saturating_sub(used) < 256 * 1024 * 1024,
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Policy {
    pub mode: &'static str,
    pub ceiling: usize,
    pub tasks: usize,
    pub tokens: u64,
    pub requests: usize,
    pub cost: u64,
    pub price_in: u64,
    pub price_out: u64,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            mode: "auto",
            ceiling: 16,
            tasks: 64,
            tokens: 0,
            requests: 512,
            cost: 0,
            price_in: 0,
            price_out: 0,
        }
    }
}

/// Bounded cooldown spread; never shortens the provider's requested wait.
fn jittered_cooldown(duration: Duration) -> Duration {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEED: AtomicU64 = AtomicU64::new(0x517cc1b727220a95);
    let bound = (duration / 8).min(Duration::from_millis(100)).as_millis() as u64;
    if bound == 0 { return duration; }
    let sample = SEED.fetch_add(0x9e3779b97f4a7c15, Ordering::Relaxed);
    duration + Duration::from_millis((sample.wrapping_mul(6364136223846793005) >> 32) % (bound + 1))
}

impl Policy {
    /// Provider admission starts at one in adaptive mode: each provider account is an
    /// independent rate-limit domain, unlike the wider local agent pool.
    pub fn provider_start(self) -> usize {
        if self.mode == "auto" { 1 } else { self.ceiling }
    }

    pub fn fixed(jobs: usize) -> Self {
        Self {
            mode: "manual",
            ceiling: jobs,
            ..Self::default()
        }
    }

    pub fn start(self) -> usize {
        if self.mode == "auto" {
            self.ceiling.min(4)
        } else {
            self.ceiling
        }
    }

    fn change(&mut self, arg: &str) -> Result<()> {
        let words: Vec<_> = arg.split_whitespace().collect();
        let number = |v: &str| {
            v.parse::<usize>()
                .ok()
                .filter(|n| (1..=2048).contains(n))
                .ok_or("expected 1..2048")
        };
        match words.as_slice() {
            ["tasks", n] => self.tasks = number(n)?,
            ["tokens", n] => self.tokens = n.parse()?,
            ["requests", n] => self.requests = n.parse::<usize>().ok().filter(|v| *v > 0).ok_or("requests must be positive")?,
            other => (self.mode, self.ceiling) = match other {
                ["auto"] => ("auto", 16),
                ["auto", n] => ("auto", number(n)?),
                ["eco"] => ("eco", 2),
                ["balanced"] => ("balanced", 4),
                ["performance"] => ("performance", 8),
                ["turbo"] => ("turbo", 16),
                ["manual", n] => ("manual", number(n)?),
                _ => return Err("/agents schedule auto [N]|eco|balanced|performance|turbo|manual N|tasks N|tokens N|requests N".into()),
            },
        }
        Ok(())
    }

    pub fn load() -> Result<Self> {
        let mut policy = Self::default();
        if let Some(file) = platform::open_config(&platform::config_root()?.join("scheduler"))? {
            let mut text = String::new();
            file.take(1025).read_to_string(&mut text)?;
            if text.len() > 1024 {
                return Err("invalid scheduler config".into());
            }
            for line in text.lines() {
                policy.change(line)?;
            }
        }
        Ok(policy)
    }

    pub fn update(arg: &str) -> Result<Self> {
        let path = platform::config_root()?.join("scheduler");
        let _lock = platform::config_lock(&path)?;
        let mut policy = Self::load()?;
        policy.change(arg)?;
        let Self {
            mode,
            ceiling,
            tasks,
            tokens,
            requests,
            ..
        } = policy;
        let mode = if matches!(mode, "auto" | "manual") {
            format!("{mode} {ceiling}")
        } else {
            mode.into()
        };
        platform::atomic_config(
            &path,
            format!("{mode}\ntasks {tasks}\ntokens {tokens}\nrequests {requests}\n").as_bytes(),
        )?;
        Ok(policy)
    }
}

/// Minimum spacing between the starts of two overlapping or queued requests against one provider in `auto` mode.
const START_PACE: Duration = Duration::from_millis(100);

pub(crate) struct State {
    active: usize,
    limit: usize,
    successes: usize,
    cooldown: Option<Instant>,
    /// When the next request against this provider may start; set by every paced start.
    next_start: Option<Instant>,
    contended: bool,
    /// A rate limit's wait: nothing starts against this provider before then, free slots
    /// notwithstanding. Separate from `cooldown`, which only limits growth.
    blocked_until: Option<Instant>,
}

pub struct Gate {
    policy: Policy,
    state: Mutex<State>,
    changed: Notify,
    waiters: AtomicUsize,
}

struct Waiting(Arc<Gate>);

impl Waiting {
    fn new(gate: Arc<Gate>) -> Self {
        gate.waiters.fetch_add(1, AtomicOrdering::SeqCst);
        Self(gate)
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.0.waiters.fetch_sub(1, AtomicOrdering::SeqCst);
    }
}

pub struct Slot(Arc<Gate>);

impl Gate {
    pub fn new_provider(policy: Policy) -> Arc<Self> {
        let start = policy.provider_start();
        Arc::new(Self {
            state: Mutex::new(State {
                active: 0,
                limit: start,
                successes: 0,
                cooldown: None,
                next_start: None,
                contended: false,
                blocked_until: None,
            }),
            changed: Notify::new(),
            waiters: AtomicUsize::new(0),
            policy,
        })
    }

    pub fn new(policy: Policy) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                active: 0,
                limit: policy.start(),
                successes: 0,
                cooldown: None,
                next_start: None,
                contended: false,
                blocked_until: None,
            }),
            changed: Notify::new(),
            waiters: AtomicUsize::new(0),
            policy,
        })
    }

    pub fn limit(&self) -> usize {
        self.state.lock().unwrap().limit
    }

    #[cfg(test)]
    pub(crate) fn waiters(&self) -> usize {
        self.waiters.load(AtomicOrdering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn active(&self) -> usize {
        self.state.lock().unwrap().active
    }

    pub fn check_pressure(&self) {
        #[cfg(target_os = "linux")]
        if self.policy.mode == "auto" && low_memory() {
            let mut state = self.state.lock().unwrap();
            state.limit = state.limit.min(2);
            let pause = Instant::now() + Duration::from_secs(5);
            state.cooldown = Some(state.cooldown.map_or(pause, |current| current.max(pause)));
            state.successes = 0;
        }
    }

    /// Waits for a free slot. The `notified()` is created before the state is checked because
    /// a `Notify` wakes it for every `notify_waiters()` back to its creation, not to its first
    /// poll: a slot released while this task is between the check and the wait is not lost.
    /// Every path that frees or adds capacity ends in `notify_waiters()`.
    pub async fn acquire(self: &Arc<Self>) -> Slot {
        let _waiting = Waiting::new(self.clone());
        loop {
            let wake = self.changed.notified();
            {
                let mut state = self.state.lock().unwrap();
                if state.active < state.limit {
                    state.active += 1;
                    return Slot(self.clone());
                }
            }
            wake.await;
        }
    }

    /// `acquire` for the requests to one provider in `auto` mode. A start additionally waits
    /// for the provider's start pace and for any wait a rate limit asked for, so requests
    /// submitted together, or released by an expiring limit, do not reach the provider in one
    /// burst. Every check and update happens under the lock; the waiting happens outside it,
    /// on a timer when the state says when to look again, otherwise on the same `Notify` as
    /// `acquire`, so a slot released meanwhile is not lost. Other modes are `acquire`.
    pub async fn acquire_paced(self: &Arc<Self>) -> Slot {
        if self.policy.mode != "auto" {
            return self.acquire().await;
        }
        let _waiting = Waiting::new(self.clone());
        loop {
            let wake = self.changed.notified();
            let look_again = {
                let mut state = self.state.lock().unwrap();
                let now = Instant::now();
                if state.blocked_until.is_some_and(|until| until <= now) {
                    state.blocked_until = None;
                }
                // A serial tool loop has no concurrent burst to smooth. Once a
                // second caller queues (even if cancelled), keep the full pace
                // until the burst drains. Never bypass a provider's cooldown.
                if state.active > 0 || state.blocked_until.is_some() {
                    state.contended = true;
                }
                let pace = if state.contended || state.cooldown.is_some_and(|t| t > now) {
                    state.next_start
                } else { None };
                let wait_until = match (state.blocked_until, pace) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                };
                match wait_until.filter(|at| *at > now) {
                    Some(at) => Some(at),
                    None if state.active < state.limit => {
                        state.active += 1;
                        if state.active == 1 { state.contended = false; }
                        state.next_start = Some(now + START_PACE);
                        return Slot(self.clone());
                    }
                    None => None,
                }
            };
            match look_again {
                Some(at) => tokio::time::sleep_until(at.into()).await,
                None => wake.await,
            }
        }
    }

    /// A provider rate limit that asks to wait `duration`: `acquire_paced` starts nothing
    /// against this provider before then, even with free slots, and a later limit only ever
    /// extends the wait. The concurrency halves and growth pauses as after `throttled`.
    pub fn throttled_for(&self, duration: Duration) {
        if self.policy.mode != "auto" {
            return;
        }
        let now = Instant::now();
        let until = now + jittered_cooldown(duration);
        let mut state = self.state.lock().unwrap();
        state.limit = (state.limit / 2).max(1);
        state.blocked_until = Some(state.blocked_until.map_or(until, |current| current.max(until)));
        let growth_pause = (now + Duration::from_secs(2)).max(until);
        state.cooldown = Some(state.cooldown.map_or(growth_pause, |current| current.max(growth_pause)));
        self.changed.notify_waiters();
        state.successes = 0;
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn throttled(&self) {
        self.throttled_for(Duration::from_secs(2));
    }

    pub fn success(&self) {
        if self.policy.mode != "auto" {
            return;
        }
        let mut state = self.state.lock().unwrap();
        if state.limit >= self.policy.ceiling
            || state.cooldown.is_some_and(|until| until > Instant::now())
        {
            return;
        }
        state.successes += 1;
        if state.successes >= state.limit && state.active >= state.limit {
            state.limit += 1;
            state.successes = 0;
            self.changed.notify_waiters();
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active -= 1;
        self.0.changed.notify_waiters();
    }
}

#[derive(Default)]
pub struct Spend {
    pub read_paths: std::collections::HashSet<String>,
    pub tools: usize,
    pub reads: usize,
    pub requests: usize,
    pub tokens: u64,
    /// What the requests still in flight reserved against the token cap.
    pub in_flight: u64,
    pub cost: u64,
    pub denied: Option<&'static str>,
    #[allow(clippy::type_complexity)]
    pub(crate) persist: Option<Arc<dyn Fn(usize, u64, u64, &'static str) -> crate::Result<()> + Send + Sync>>,
    pub(crate) error: Option<String>,
}

impl Spend {
    pub(crate) fn ledger_error(&self) -> Option<String> {
        self.error.clone()
    }

    fn check(&self) -> Result<()> {
        match &self.error {
            Some(error) => Err(format!("turn budget ledger error: {error}").into()),
            None => Ok(()),
        }
    }

    fn save(&mut self, state: &'static str) -> Result<()> {
        self.check()?;
        if let Some(persist) = &self.persist
            && let Err(error) = persist(self.requests, self.tokens, self.in_flight, state) {
                let text = format!("turn budget ledger error: {error}");
                self.error = Some(error.to_string());
                return Err(text.into());
            }
        Ok(())
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub const MAX_PRICE_PER_KTOK: u64 = 1_000_000;

#[derive(Clone)]
pub struct Budget(
    pub Policy,
    pub Arc<Mutex<Spend>>,
    pub Arc<tokio::sync::Mutex<()>>,
    pub Option<Instant>,
);

impl Budget {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn new(mut policy: Policy) -> Self {
        policy.price_in = policy.price_in.min(MAX_PRICE_PER_KTOK);
        policy.price_out = policy.price_out.min(MAX_PRICE_PER_KTOK);
        Self(policy, Arc::default(), Arc::default(), None)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn with_deadline(mut self, deadline: Option<Instant>) -> Self {
        self.3 = deadline;
        self
    }

    /// Admits one request against the shared limits. The request is counted, and its
    /// `estimate` is reserved against the token cap together with everything spent and
    /// everything other requests still in flight reserved: requests that run at the
    /// same time cannot each pass a check none of the others has reached yet, and a
    /// request that is never answered does not spend the cap. What the provider
    /// reports later replaces the estimate through [`Reservation::settle`].
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn request(&self, estimate: u64) -> Result<Reservation> {
        self.reserve(estimate, None)
    }

    /// Serializes requests under a monetary cap, matching the turn's single shared
    /// spending window: concurrent callers wait their turn and later admissions see
    /// the settled cost instead of all passing against the same stale total.
    pub async fn admit(&self, estimate: u64) -> Result<Reservation> {
        let gate = if self.0.cost > 0 {
            Some(self.2.clone().lock_owned().await)
        } else {
            None
        };
        self.reserve(estimate, gate)
    }

    fn reserve(
        &self,
        estimate: u64,
        gate: Option<tokio::sync::OwnedMutexGuard<()>>,
    ) -> Result<Reservation> {
        let mut spend = self.1.lock().unwrap();
        spend.check()?;
        if let Some(deadline) = self.3 {
            if spend.denied.is_none() && Instant::now() >= deadline {
                spend.denied = Some("deadline");
            }
            if let Some(reason) = spend.denied {
                return Err(format!("shared {reason} reached").into());
            }
        }
        if self.0.cost > 0 {
            let rate = self.0.price_in.max(self.0.price_out);
            let prospective = estimate.saturating_mul(rate).saturating_add(999) / 1000;
            if spend.denied.is_none()
                && (spend.cost >= self.0.cost
                    || spend.cost.saturating_add(prospective) > self.0.cost)
            {
                spend.denied = Some("cost_limit");
            }
            if let Some(reason) = spend.denied {
                return Err(format!("shared {reason} reached").into());
            }
        }
        if spend.requests >= self.0.requests {
            return Err("shared request_limit reached".into());
        }
        if self.0.tokens > 0
            && spend
                .tokens
                .saturating_add(spend.in_flight)
                .saturating_add(estimate)
                > self.0.tokens
        {
            return Err("shared token_limit reached".into());
        }
        spend.requests += 1;
        spend.in_flight += estimate;
        if let Err(error) = spend.save("dispatched") {
            spend.requests -= 1;
            spend.in_flight = spend.in_flight.saturating_sub(estimate);
            return Err(error);
        }
        Ok(Reservation {
            budget: self.clone(),
            estimate,
            held: true,
            deadline: self.3,
            _gate: gate,
        })
    }

    pub fn mark_deadline(&self) {
        let mut spend = self.1.lock().unwrap();
        if spend.denied.is_none() {
            spend.denied = Some("deadline");
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn stop_reason(&self) -> Option<&'static str> {
        self.1.lock().unwrap().denied
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn cost_spent(&self) -> u64 {
        self.1.lock().unwrap().cost
    }
}

/// One admitted request's hold on the shared token budget. It is settled with the
/// usage the provider reported; dropped without settling, as on a failed attempt, it
/// only gives the estimate back.
pub struct Reservation {
    budget: Budget,
    estimate: u64,
    held: bool,
    deadline: Option<Instant>,
    _gate: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Reservation {
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// Records `usage` tokens as spent and releases the estimate.
    pub fn settle(self, usage: u64) -> Result<()> {
        self.settle_usage(0, 0, usage)
    }

    pub fn settle_usage(mut self, prompt: u64, completion: u64, usage: u64) -> Result<()> {
        let mut spend = self.budget.1.lock().unwrap();
        if self.held {
            self.held = false;
            spend.in_flight = spend.in_flight.saturating_sub(self.estimate);
        }
        spend.tokens = spend.tokens.saturating_add(usage);
        if self.budget.0.cost > 0 {
            let numerator = prompt
                .saturating_mul(self.budget.0.price_in)
                .saturating_add(completion.saturating_mul(self.budget.0.price_out));
            let charge = numerator.saturating_add(999) / 1000;
            spend.cost = spend.cost.saturating_add(charge);
        }
        spend.save("settled")
    }

    /// Refunds both token and request reservations for a request proven never dispatched.
    pub fn unsent(mut self) -> Result<()> {
        if self.held {
            self.held = false;
            let mut spend = self.budget.1.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            spend.in_flight = spend.in_flight.saturating_sub(self.estimate);
            spend.requests = spend.requests.saturating_sub(1);
            spend.save("refunded")?;
        }
        Ok(())
    }

    /// Releases the token estimate of an attempted request, keeping the request count.
    pub fn release(mut self) -> Result<()> {
        self.release_inner()
    }

    fn release_inner(&mut self) -> Result<()> {
        if !self.held {
            return Ok(());
        }
        self.held = false;
        let mut spend = self
            .budget
            .1
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        spend.in_flight = spend.in_flight.saturating_sub(self.estimate);
        spend.save("refunded")
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let _ = self.release_inner();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn saturation_grows_and_rate_limits_reduce_admission() {
        let gate = Gate::new(Policy::default());
        let mut slots = Vec::new();
        for _ in 0..4 {
            slots.push(gate.acquire().await);
        }
        for _ in 0..4 {
            gate.success();
        }
        assert_eq!(gate.limit(), 5);
        gate.throttled();
        gate.throttled();
        assert_eq!(gate.limit(), 1);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), gate.acquire())
                .await
                .is_err()
        );
        drop(slots);
        let _one = gate.acquire().await;
        gate.success();
        assert_eq!(gate.limit(), 1);
        gate.state.lock().unwrap().cooldown = None;
        gate.success();
        assert_eq!(gate.limit(), 2);
    }

    #[test]
    fn in_flight_estimates_count_against_the_token_cap_until_settled() {
        let budget = Budget::new(Policy { tokens: 1000, ..Policy::default() });
        let admitted = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| scope.spawn(|| budget.request(400)))
                .collect();
            handles
                .into_iter()
                .filter_map(|handle| handle.join().unwrap().ok())
                .collect::<Vec<_>>()
        });
        assert_eq!(admitted.len(), 2, "a third estimate would pass the cap");
        let refused = budget.request(400).err().unwrap().to_string();
        assert!(refused.contains("token_limit"), "{refused}");
        {
            let spend = budget.1.lock().unwrap();
            assert_eq!(spend.requests, 2, "a refused request is not counted");
            assert_eq!(spend.in_flight, 800);
            assert_eq!(spend.tokens, 0, "nothing is spent before a reply");
        }
        // A failed attempt gives its estimate back without spending anything.
        let mut held = admitted;
        drop(held.pop());
        assert_eq!(budget.1.lock().unwrap().in_flight, 400);
        let last = budget.request(400).ok().unwrap();
        last.settle(400).unwrap();
        held.remove(0).settle(400).unwrap();
        {
            let spend = budget.1.lock().unwrap();
            assert_eq!(spend.in_flight, 0);
            assert_eq!(spend.tokens, 800, "the reported usage replaces the estimate");
            assert_eq!(spend.requests, 3);
        }
        assert!(
            budget.request(400).is_err(),
            "800 spent leaves room for less than one estimate"
        );
        let spend = budget.1.lock().unwrap();
        assert_eq!((spend.in_flight, spend.tokens, spend.requests), (0, 800, 3));
    }

    /// `acquire` creates its waiter before it looks at the state and polls it only afterwards,
    /// so a `Slot` dropped in between (`Slot::drop`'s `notify_waiters()`) must still reach the
    /// waiter's first poll. The gap sits inside one poll of `acquire`, so only another thread can
    /// release into it; here it is reproduced step by step with a no-op waker, without a runtime
    /// or a timer. Tokio documents this for `notify_waiters()`, the only method the gate uses;
    /// `enable()` exists for `notify_one()`, which it never calls.
    #[test]
    fn a_release_between_creating_the_waiter_and_its_first_poll_is_not_lost() {
        use std::future::Future;
        use std::pin::pin;
        use std::task::{Context, Poll, Waker};

        let mut cx = Context::from_waker(Waker::noop());

        let changed = Notify::new();
        let mut wake = pin!(changed.notified());
        changed.notify_waiters();
        assert!(
            matches!(wake.as_mut().poll(&mut cx), Poll::Ready(())),
            "the release before the first poll was lost"
        );

        // The same release must reach the unpolled waiter while others are already parked.
        let changed = Notify::new();
        let mut parked = pin!(changed.notified());
        assert!(matches!(parked.as_mut().poll(&mut cx), Poll::Pending));
        let mut late = pin!(changed.notified());
        changed.notify_waiters();
        assert!(matches!(parked.as_mut().poll(&mut cx), Poll::Ready(())));
        assert!(
            matches!(late.as_mut().poll(&mut cx), Poll::Ready(())),
            "the release before the first poll was lost"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_slot_released_before_a_waiter_runs_admits_that_waiter() {
        let gate = Gate::new(Policy::fixed(1));
        let held = gate.acquire().await;
        let waiter = tokio::spawn({
            let gate = gate.clone();
            async move { gate.acquire().await }
        });
        // The spawned task has not been polled once: release the only slot first.
        drop(held);
        tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("the release before the first poll was lost")
            .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_cancelled_waiter_leaves_the_gate_as_full_as_it_found_it() {
        let gate = Gate::new(Policy::fixed(2));
        let held = [gate.acquire().await, gate.acquire().await];
        let mut waiters = tokio::task::JoinSet::new();
        for _ in 0..16 {
            let gate = gate.clone();
            waiters.spawn(async move {
                tokio::time::timeout(Duration::from_millis(5), gate.acquire())
                    .await
                    .is_err()
            });
        }
        let mut cancelled = 0;
        while let Some(result) = waiters.join_next().await {
            assert!(result.unwrap(), "the gate was full, so the waiter had to time out");
            cancelled += 1;
        }
        assert_eq!(cancelled, 16);
        {
            let state = gate.state.lock().unwrap();
            assert_eq!((state.active, state.limit), (2, 2), "a cancelled waiter keeps nothing");
        }
        drop(held);
        let again = [gate.acquire().await, gate.acquire().await];
        assert!(
            tokio::time::timeout(Duration::from_millis(5), gate.acquire())
                .await
                .is_err(),
            "cancelled waiters must not leave admission behind"
        );
        drop(again);
        assert_eq!(gate.state.lock().unwrap().active, 0);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn under_pressure_only_real_capacity_is_admitted_and_growth_wakes_a_waiter() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        async fn settle() {
            // A waiter woken before this point runs before the caller resumes.
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
        }

        let admitted = Arc::new(AtomicUsize::new(0));
        let gate = Gate::new(Policy::default());
        let mut held = Vec::new();
        for _ in 0..gate.limit() {
            held.push(gate.acquire().await);
        }
        let mut waiters = tokio::task::JoinSet::new();
        for _ in 0..3 {
            let gate = gate.clone();
            let admitted = admitted.clone();
            waiters.spawn(async move {
                let slot = tokio::time::timeout(Duration::from_secs(2), gate.acquire())
                    .await
                    .expect("a parked waiter was never woken");
                admitted.fetch_add(1, Ordering::SeqCst);
                std::future::pending::<()>().await;
                drop(slot);
            });
        }
        settle().await;
        assert_eq!(admitted.load(Ordering::SeqCst), 0);

        // The limit halves under the four held slots: releases down to it admit nobody.
        gate.throttled();
        assert_eq!(gate.limit(), 2);
        for active in [3, 2] {
            drop(held.pop());
            settle().await;
            let state = gate.state.lock().unwrap();
            assert_eq!((state.active, admitted.load(Ordering::SeqCst)), (active, 0));
        }
        // One real free slot admits exactly one of the woken waiters; the rest park again.
        drop(held.pop());
        settle().await;
        assert_eq!(
            (gate.state.lock().unwrap().active, admitted.load(Ordering::SeqCst)),
            (2, 1)
        );

        // Growth through `success` admits a parked waiter without any release.
        gate.state.lock().unwrap().cooldown = None;
        gate.success();
        gate.success();
        settle().await;
        assert_eq!(
            (gate.limit(), gate.state.lock().unwrap().active, admitted.load(Ordering::SeqCst)),
            (3, 3, 2)
        );

        waiters.abort_all();
        while waiters.join_next().await.is_some() {}
        drop(held.pop());
        assert_eq!(gate.state.lock().unwrap().active, 0);
    }

    /// The shape at the call sites: many waiters at once, slots turning over under them, no
    /// timeout around the wait. A lost wakeup shows up as the deadline expiring.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn waiters_contending_for_turning_over_slots_are_all_admitted() {
        let gate = Gate::new(Policy::fixed(3));
        for _ in 0..4 {
            let start = Arc::new(tokio::sync::Barrier::new(64 + 1));
            let mut waiters = tokio::task::JoinSet::new();
            for _ in 0..64 {
                let gate = gate.clone();
                let start = start.clone();
                waiters.spawn(async move {
                    start.wait().await;
                    let slot = tokio::time::timeout(Duration::from_secs(5), gate.acquire())
                        .await
                        .expect("a waiter lost its wakeup");
                    {
                        let state = gate.state.lock().unwrap();
                        assert!(
                            state.active <= state.limit,
                            "{} active for a limit of {}",
                            state.active,
                            state.limit
                        );
                    }
                    tokio::task::yield_now().await;
                    drop(slot);
                });
            }
            start.wait().await;
            let mut finished = 0;
            while let Some(result) = waiters.join_next().await {
                result.unwrap();
                finished += 1;
            }
            assert_eq!(finished, 64);
            assert_eq!(gate.state.lock().unwrap().active, 0);
        }
    }

    const SHORT: Duration = Duration::from_millis(20);
    /// Well under `START_PACE`, yet loose enough for a loaded machine.
    const PROMPT: Duration = Duration::from_millis(50);
    const LATE: Duration = Duration::from_millis(95);
    const BOUND: Duration = Duration::from_secs(3);

    async fn tri54_paced(gate: &Arc<Gate>) -> (Instant, Slot) {
        let slot = tokio::time::timeout(BOUND, gate.acquire_paced())
            .await
            .expect("a paced waiter was never admitted");
        (Instant::now(), slot)
    }

    /// Four paced waiters that must each give up within `SHORT`, taking no slot.
    async fn tri54_waiters_give_up(gate: &Arc<Gate>) {
        let mut waiters = tokio::task::JoinSet::new();
        for _ in 0..4 {
            let gate = gate.clone();
            waiters.spawn(async move {
                tokio::time::timeout(SHORT, gate.acquire_paced()).await.is_err()
            });
        }
        while let Some(result) = waiters.join_next().await {
            assert!(result.unwrap(), "a waiter was admitted");
        }
    }

    fn tri54_state(gate: &Gate) -> (usize, Option<Instant>, Option<Instant>, Option<Instant>) {
        let s = gate.state.lock().unwrap();
        (s.active, s.next_start, s.blocked_until, s.cooldown)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn serial_completion_skips_burst_spacing_but_not_throttling() {
        let gate = Gate::new(Policy::default());
        let began = Instant::now();
        for _ in 0..10 { drop(gate.acquire_paced().await); }
        assert!(began.elapsed() < PROMPT);
        gate.throttled_for(Duration::from_secs(1));
        assert!(tokio::time::timeout(SHORT, gate.acquire_paced()).await.is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tri54_auto_requests_to_one_provider_start_paced() {
        let gate = Gate::new(Policy::default());
        let began = Instant::now();
        let (a, b, c, d) = tokio::join!(
            tri54_paced(&gate),
            tri54_paced(&gate),
            tri54_paced(&gate),
            tri54_paced(&gate)
        );
        let mut starts = [a.0, b.0, c.0, d.0];
        starts.sort();
        assert!(starts[0] - began < START_PACE, "the first starts at once: {starts:?}");
        for pair in starts.windows(2) {
            assert!(pair[1] - pair[0] >= LATE, "later requests wait for the pace: {starts:?}");
        }
        assert_eq!(gate.state.lock().unwrap().active, 4, "all four hold their slot");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tri54_fixed_mode_has_no_pace_and_no_provider_wait() {
        let gate = Gate::new(Policy::fixed(3));
        let began = Instant::now();
        let held = tokio::join!(tri54_paced(&gate), tri54_paced(&gate), tri54_paced(&gate));
        for at in [held.0.0, held.1.0, held.2.0] {
            assert!(at - began < PROMPT, "a fixed slot waits for no pace: {:?}", at - began);
        }
        gate.throttled_for(Duration::from_secs(10));
        assert_eq!(tri54_state(&gate), (3, None, None, None));
        drop(held.2);
        let released = Instant::now();
        let (again_at, again) = tri54_paced(&gate).await;
        assert!(
            again_at - released < PROMPT,
            "a freed fixed slot is refilled at once: {:?}",
            again_at - released
        );
        assert_eq!(gate.state.lock().unwrap().active, 3);
        drop((held.0, held.1, again));
        assert_eq!(tri54_state(&gate), (0, None, None, None));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tri54_providers_are_paced_independently() {
        let (a, b) = (Gate::new(Policy::default()), Gate::new(Policy::default()));
        let (_, first) = tri54_paced(&a).await;
        assert!(tokio::time::timeout(SHORT, a.acquire_paced()).await.is_err());
        let (at, other) = tri54_paced(&b).await;
        assert!(at < first_pace(&a), "a wait on one provider holds the other");
        drop((first, other));
        a.throttled_for(Duration::from_secs(10));
        let (_, again) = tri54_paced(&b).await;
        drop(again);
        let s = tri54_state(&b);
        assert_eq!((s.0, s.2, s.3), (0, None, None), "no wait or pause leaks across: {s:?}");
        assert!(s.1.is_some(), "a provider keeps only its own pace");
    }

    fn first_pace(gate: &Gate) -> Instant {
        gate.state.lock().unwrap().next_start.unwrap()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tri54_throttled_for_holds_free_slots_until_the_latest_deadline() {
        let gate = Gate::new(Policy::default());
        let before = Instant::now();
        gate.throttled_for(Duration::from_secs(10));
        assert_eq!(gate.limit(), 2);
        let first_deadline = tri54_state(&gate).2;
        assert!(
            first_deadline.unwrap() >= before + Duration::from_secs(10),
            "the first limit's full wait is kept"
        );
        assert!(
            tokio::time::timeout(SHORT, gate.acquire_paced()).await.is_err(),
            "a free slot is not a start during the wait"
        );
        gate.throttled_for(Duration::from_millis(100));
        assert_eq!(
            tri54_state(&gate),
            (0, None, first_deadline, first_deadline),
            "a shorter limit shortens neither the wait nor the pause"
        );
        // Bring the ten-second wait near, with room for a queue; nothing else changes.
        let near = Instant::now() + Duration::from_millis(30);
        gate.state.lock().unwrap().blocked_until = Some(near);
        gate.state.lock().unwrap().limit = 4;
        let (a, b, c) = tokio::join!(tri54_paced(&gate), tri54_paced(&gate), tri54_paced(&gate));
        let mut starts = [a.0, b.0, c.0];
        starts.sort();
        assert!(starts[0] >= near, "admitted before the limit's wait ended");
        for pair in starts.windows(2) {
            assert!(pair[1] - pair[0] >= LATE, "the queue restarts at the pace: {starts:?}");
        }
        assert_eq!(tri54_state(&gate).2, None, "an expired wait is dropped");
        drop((a.1, b.1, c.1));
        assert_eq!(gate.state.lock().unwrap().active, 0);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tri54_cancelled_paced_waiters_leave_no_admission_behind() {
        let gate = Gate::new(Policy::default());
        let held = tokio::join!(gate.acquire(), gate.acquire(), gate.acquire(), gate.acquire());
        tri54_waiters_give_up(&gate).await;
        assert_eq!(tri54_state(&gate), (4, None, None, None));
        drop(held);
        let (_, first) = tri54_paced(&gate).await;
        let pace = first_pace(&gate);
        tri54_waiters_give_up(&gate).await;
        assert_eq!(tri54_state(&gate).1, Some(pace), "a cancelled waiter keeps no pace");
        drop(first);
        let (next_at, next) = tri54_paced(&gate).await;
        assert!(next_at >= pace);
        drop(next);
        assert_eq!(gate.state.lock().unwrap().active, 0);
    }
    /// Poisoned mutexes must still release their slot and reservation during unwind.
    /// The double panic aborts the process, so the regression runs in a child.
    #[tokio::test]
    async fn fs_p2_g3_c04_scheduler_poisoned_drop_cleans_up_in_child() {
        const NAME: &str =
            "scheduler::tests::fs_p2_g3_c04_scheduler_poisoned_drop_cleans_up_in_child";
        if std::env::var_os("LYON_TEST_FS_P2_G3_C04_SCHEDULER").is_some() {
            let gate = Gate::new(Policy::fixed(1));
            let slot = gate.acquire().await;
            let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _state = gate.state.lock().unwrap();
                panic!("poison scheduler gate state");
            }));
            assert!(poisoned.is_err());
            assert!(gate.state.is_poisoned());
            let unwind = std::thread::spawn(move || {
                let _slot = slot;
                panic!("unwind through Slot::drop");
            });
            assert!(unwind.join().is_err());
            let state = gate.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            assert_eq!(state.active, 0, "a poisoned Slot::drop must still release the slot");

            let budget = Budget::new(Policy { tokens: 100, ..Policy::default() });
            let reservation = budget.request(50).unwrap();
            let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _spend = budget.1.lock().unwrap();
                panic!("poison scheduler budget");
            }));
            assert!(poisoned.is_err());
            assert!(budget.1.is_poisoned());
            let unwind = std::thread::spawn(move || {
                let _reservation = reservation;
                panic!("unwind through Reservation::drop");
            });
            assert!(unwind.join().is_err());
            let spend = budget.1.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            assert_eq!(spend.in_flight, 0, "a poisoned Reservation::drop must still release the estimate");
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME])
            .env("LYON_TEST_FS_P2_G3_C04_SCHEDULER", "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "poisoned scheduler drop aborted or failed in child: {stderr}"
        );
        assert!(
            stdout.contains(&format!("test {NAME} ... ok")) && stdout.contains("1 passed"),
            "the child test did not run exactly once; stdout: {stdout}"
        );
    }

    #[tokio::test]
    async fn fs_p2_g3_c04_scheduler_normal_drop_control() {
        let gate = Gate::new(Policy::fixed(1));
        let slot = gate.acquire().await;
        drop(slot);
        assert_eq!(gate.state.lock().unwrap().active, 0);

        let budget = Budget::new(Policy { tokens: 100, ..Policy::default() });
        let reservation = budget.request(50).unwrap();
        drop(reservation);
        assert_eq!(budget.1.lock().unwrap().in_flight, 0);
    }

    #[tokio::test]
    async fn run_06_cost_limit_boundary_matrix() {
        for (steps, want_ok, want_deny) in [(999usize, 999, false), (1000, 1000, false), (1001, 1000, true)] {
            let budget = Budget::new(Policy { cost: 1000, price_in: 1, price_out: 1, requests: 2000, ..Policy::default() });
            let mut admitted = 0;
            let mut denied = false;
            for _ in 0..steps {
                match budget.admit(10).await {
                    Ok(reservation) => {
                        admitted += 1;
                        reservation.settle_usage(500, 500, 1000).unwrap();
                    }
                    Err(error) => {
                        assert!(error.to_string().contains("cost_limit"), "{error}");
                        denied = true;
                        break;
                    }
                }
            }
            assert_eq!(admitted, want_ok, "steps={steps}");
            assert_eq!(denied, want_deny, "steps={steps}");
            assert!(budget.cost_spent() <= 1000);
            if want_deny {
                assert_eq!(budget.stop_reason(), Some("cost_limit"));
                assert!(budget.admit(1).await.is_err(), "a denied cap stays closed");
            }
        }
    }

    #[tokio::test]
    async fn run_06_cost_limit_concurrent_reservations_share_one_cap() {
        let budget = Budget::new(Policy { cost: 10, price_in: 1, price_out: 1, ..Policy::default() });
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..40 {
            let budget = budget.clone();
            tasks.spawn(async move {
                match tokio::time::timeout(Duration::from_millis(80), budget.admit(1)).await {
                    Ok(Ok(reservation)) => {
                        tokio::time::sleep(Duration::from_millis(2)).await;
                        reservation.settle_usage(1000, 0, 1000).unwrap();
                        true
                    }
                    Ok(Err(error)) => {
                        assert!(error.to_string().contains("cost_limit"), "{error}");
                        false
                    }
                    Err(_) => false,
                }
            });
        }
        let mut admitted = 0;
        while let Some(result) = tasks.join_next().await {
            admitted += usize::from(result.unwrap());
        }
        assert!(admitted <= 10, "admitted {admitted} reservations past a cap of 10");
        assert_eq!(budget.cost_spent(), (admitted as u64));
        assert_eq!(budget.stop_reason(), Some("cost_limit"));
    }

    #[tokio::test]
    async fn run_06_deadline_stops_and_is_not_refunded() {
        let deadline = Instant::now() + Duration::from_millis(25);
        let budget = Budget::new(Policy { cost: 100, price_in: 1, price_out: 1, ..Policy::default() })
            .with_deadline(Some(deadline));
        let reservation = budget.admit(1).await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        reservation.settle_usage(500, 500, 1000).unwrap();
        assert_eq!(budget.cost_spent(), 1, "work dispatched before the deadline is charged");
        let error = budget.admit(1).await.err().unwrap().to_string();
        assert!(error.contains("deadline"), "{error}");
        assert!(budget.admit(1).await.is_err(), "settling does not reopen an expired deadline");
        assert_eq!(budget.stop_reason(), Some("deadline"));
    }

    #[tokio::test]
    async fn run_06_cost_limit_prices_are_bounded_and_round_up() {
        let budget = Budget::new(Policy {
            cost: 100,
            price_in: u64::MAX,
            price_out: MAX_PRICE_PER_KTOK + 1,
            ..Policy::default()
        });
        assert_eq!(budget.0.price_in, MAX_PRICE_PER_KTOK);
        assert_eq!(budget.0.price_out, MAX_PRICE_PER_KTOK);
        let rounded = Budget::new(Policy { cost: 100, price_in: 1, price_out: 0, ..Policy::default() });
        rounded.admit(1).await.unwrap().settle_usage(1, 0, 1).unwrap();
        assert_eq!(rounded.cost_spent(), 1);
    }

    #[tokio::test]
    async fn run_06_single_request_cannot_admit_past_remaining_cost() {
        let budget = Budget::new(Policy { cost: 10, price_in: 1, price_out: 1, ..Policy::default() });
        // 15k tokens at 1/k is prospective cost 15 against a hard limit of 10.
        let error = budget.admit(15_000).await.err().unwrap().to_string();
        assert!(error.contains("cost_limit"), "{error}");
        assert_eq!(budget.stop_reason(), Some("cost_limit"));
        assert_eq!(budget.cost_spent(), 0, "a refused request is never charged");

        let budget = Budget::new(Policy { cost: 10, price_in: 1, price_out: 1, ..Policy::default() });
        budget.admit(6_000).await.unwrap().settle_usage(6_000, 0, 6_000).unwrap();
        assert_eq!(budget.cost_spent(), 6);
        let error = budget.admit(5_000).await.err().unwrap().to_string();
        assert!(error.contains("cost_limit"), "{error}");
        let exact = Budget::new(Policy { cost: 10, price_in: 1, price_out: 1, ..Policy::default() });
        exact.admit(6_000).await.unwrap().settle_usage(6_000, 0, 6_000).unwrap();
        exact.admit(4_000).await.unwrap().settle_usage(4_000, 0, 4_000).unwrap();
        assert_eq!(exact.cost_spent(), 10);
    }
}

#[cfg(test)]
mod w4_02_tests {
    use super::*;

    #[tokio::test]
    async fn model03_provider_policy_starts_at_one_and_recovers_additively() {
        assert_eq!(Policy::default().start(), 4, "local agent pool keeps its wider start");
        assert_eq!(Policy::default().provider_start(), 1, "provider admission starts at one");
        assert_eq!(Policy::fixed(7).provider_start(), 7, "manual limits are preserved");
        let gate = Gate::new_provider(Policy::default());
        assert_eq!(gate.limit(), 1);
        let slot = gate.acquire().await;
        assert_eq!(gate.limit(), 1);
        gate.success();
        assert_eq!(gate.limit(), 2, "a successful full-limit request grows additively");
        drop(slot);
        assert_eq!(gate.limit(), 2, "a complete uncontended request grows additively");
    }

    #[tokio::test]
    async fn model06_unsent_refunds_token_and_request_while_dispatched_keeps_request() {
        let budget = Budget(Policy { tokens: 100, requests: 10, ..Policy::default() }, Arc::default(), Arc::default(), None);
        let unsent = budget.request(40).unwrap();
        assert_eq!(budget.1.lock().unwrap().requests, 1);
        assert_eq!(budget.1.lock().unwrap().in_flight, 40);
        unsent.unsent().unwrap();
        assert_eq!(budget.1.lock().unwrap().requests, 0);
        assert_eq!(budget.1.lock().unwrap().in_flight, 0);

        let dispatched = budget.request(40).unwrap();
        drop(dispatched);
        assert_eq!(budget.1.lock().unwrap().requests, 1, "uncertain dispatch retains request charge");
        assert_eq!(budget.1.lock().unwrap().in_flight, 0);
    }

    #[test]
    fn ledger_persistence_errors_propagate_from_settle_and_release() {
        let budget = Budget(
            Policy { tokens: 100, requests: 10, ..Policy::default() },
            Arc::new(Mutex::new(Spend {
                persist: Some(Arc::new(|_, _, _, state| if state == "dispatched" { Ok(()) } else { Err("disk full".into()) })),
                ..Spend::default()
            })),
            Arc::default(),
            None,
        );
        let error = budget.request(10).unwrap().settle(5).unwrap_err().to_string();
        assert!(error.contains("turn budget ledger error: disk full"), "{error}");
        assert!(budget.request(10).is_err(), "ledger failure blocks further budget admission");

        let budget = Budget(
            Policy { tokens: 100, requests: 10, ..Policy::default() },
            Arc::new(Mutex::new(Spend {
                persist: Some(Arc::new(|_, _, _, state| if state == "dispatched" { Ok(()) } else { Err("disk full".into()) })),
                ..Spend::default()
            })),
            Arc::default(),
            None,
        );
        let error = budget.request(10).unwrap().release().unwrap_err().to_string();
        assert!(error.contains("turn budget ledger error: disk full"), "{error}");
    }
}
