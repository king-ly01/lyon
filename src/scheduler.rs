use crate::{Result, platform};
use std::{
    io::Read,
    sync::{Arc, Mutex},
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
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            mode: "auto",
            ceiling: 16,
            tasks: 64,
            tokens: 0,
            requests: 512,
        }
    }
}

impl Policy {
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

struct State {
    active: usize,
    limit: usize,
    successes: usize,
    cooldown: Option<Instant>,
}

pub struct Gate {
    policy: Policy,
    state: Mutex<State>,
    changed: Notify,
}

pub struct Slot(Arc<Gate>);

impl Gate {
    pub fn new(policy: Policy) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                active: 0,
                limit: policy.start(),
                successes: 0,
                cooldown: None,
            }),
            changed: Notify::new(),
            policy,
        })
    }

    pub fn limit(&self) -> usize {
        self.state.lock().unwrap().limit
    }

    pub fn check_pressure(&self) {
        #[cfg(target_os = "linux")]
        if self.policy.mode == "auto" && low_memory() {
            let mut state = self.state.lock().unwrap();
            state.limit = state.limit.min(2);
            state.cooldown = Some(Instant::now() + Duration::from_secs(5));
            state.successes = 0;
        }
    }

    pub async fn acquire(self: &Arc<Self>) -> Slot {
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

    pub fn throttled(&self) {
        if self.policy.mode != "auto" {
            return;
        }
        let mut state = self.state.lock().unwrap();
        state.limit = (state.limit / 2).max(1);
        state.cooldown = Some(Instant::now() + Duration::from_secs(2));
        state.successes = 0;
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
        self.0.state.lock().unwrap().active -= 1;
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
}

#[derive(Clone)]
pub struct Budget(pub Policy, pub Arc<Mutex<Spend>>);

impl Budget {
    /// Admits one request against the shared limits. The request is counted, and its
    /// `estimate` is reserved against the token cap together with everything spent and
    /// everything other requests still in flight reserved: requests that run at the
    /// same time cannot each pass a check none of the others has reached yet, and a
    /// request that is never answered does not spend the cap. What the provider
    /// reports later replaces the estimate through [`Reservation::settle`].
    pub fn request(&self, estimate: u64) -> Result<Reservation> {
        let mut spend = self.1.lock().unwrap();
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
        Ok(Reservation {
            budget: self.clone(),
            estimate,
            held: true,
        })
    }
}

/// One admitted request's hold on the shared token budget. It is settled with the
/// usage the provider reported; dropped without settling, as on a failed attempt, it
/// only gives the estimate back.
pub struct Reservation {
    budget: Budget,
    estimate: u64,
    held: bool,
}

impl Reservation {
    /// Records `usage` tokens as spent and releases the estimate.
    pub fn settle(mut self, usage: u64) {
        let mut spend = self.budget.1.lock().unwrap();
        if self.held {
            self.held = false;
            spend.in_flight = spend.in_flight.saturating_sub(self.estimate);
        }
        spend.tokens = spend.tokens.saturating_add(usage);
    }

    fn release(&mut self) {
        if self.held {
            self.held = false;
            let mut spend = self.budget.1.lock().unwrap();
            spend.in_flight = spend.in_flight.saturating_sub(self.estimate);
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.release();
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
        let budget = Budget(Policy { tokens: 1000, ..Policy::default() }, Arc::default());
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
        last.settle(400);
        held.remove(0).settle(400);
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
}
