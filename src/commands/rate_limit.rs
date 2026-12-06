use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

const PER_USER_COOLDOWN: Duration = Duration::from_secs(2);
const GLOBAL_WINDOW: Duration = Duration::from_secs(60);
const GLOBAL_MAX: usize = 30;
const USER_MAP_LIMIT: usize = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Allow,
    UserLimited,
    GlobalLimited,
}

pub struct RateLimiter {
    users: Mutex<HashMap<String, Instant>>,
    global: Mutex<VecDeque<Instant>>,
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl RateLimiter {
    pub fn new() -> Self {
        Self {
            users: Mutex::new(HashMap::new()),
            global: Mutex::new(VecDeque::new()),
        }
    }

    fn lock_users(&self) -> MutexGuard<'_, HashMap<String, Instant>> {
        self.users.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_global(&self) -> MutexGuard<'_, VecDeque<Instant>> {
        self.global.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn check(&self, key: &str, now: Instant) -> Decision {
        {
            let users = self.lock_users();
            if let Some(last) = users.get(key) {
                if now.saturating_duration_since(*last) < PER_USER_COOLDOWN {
                    return Decision::UserLimited;
                }
            }
        }

        {
            let mut global = self.lock_global();
            while global
                .front()
                .is_some_and(|t| now.saturating_duration_since(*t) >= GLOBAL_WINDOW)
            {
                global.pop_front();
            }
            if global.len() >= GLOBAL_MAX {
                return Decision::GlobalLimited;
            }
        }

        {
            let mut users = self.lock_users();
            if users.len() > USER_MAP_LIMIT {
                users.retain(|_, t| now.saturating_duration_since(*t) <= PER_USER_COOLDOWN * 10);
            }
            users.insert(key.to_string(), now);
        }
        self.lock_global().push_back(now);

        Decision::Allow
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_command_is_allowed() {
        let limiter = RateLimiter::new();
        let t = Instant::now();
        assert_eq!(limiter.check("user-a", t), Decision::Allow);
    }

    #[test]
    fn same_user_within_cooldown_is_limited_then_allowed() {
        let limiter = RateLimiter::new();
        let t = Instant::now();
        assert_eq!(limiter.check("user-a", t), Decision::Allow);
        assert_eq!(limiter.check("user-a", t + Duration::from_secs(1)), Decision::UserLimited);
        assert_eq!(limiter.check("user-a", t + Duration::from_secs(2)), Decision::Allow);
    }

    #[test]
    fn cooldown_is_per_user() {
        let limiter = RateLimiter::new();
        let t = Instant::now();
        assert_eq!(limiter.check("user-a", t), Decision::Allow);
        assert_eq!(limiter.check("user-b", t), Decision::Allow);
        assert_eq!(limiter.check("user-a", t + Duration::from_secs(1)), Decision::UserLimited);
        assert_eq!(limiter.check("user-b", t + Duration::from_secs(1)), Decision::UserLimited);
    }

    #[test]
    fn rejected_call_does_not_extend_cooldown() {
        let limiter = RateLimiter::new();
        let t = Instant::now();
        assert_eq!(limiter.check("user-a", t), Decision::Allow);
        assert_eq!(limiter.check("user-a", t + Duration::from_secs(1)), Decision::UserLimited);
        assert_eq!(limiter.check("user-a", t + Duration::from_secs(2)), Decision::Allow);
    }

    #[test]
    fn global_limit_applies_across_users_and_expires() {
        let limiter = RateLimiter::new();
        let t = Instant::now();
        for i in 0..GLOBAL_MAX {
            assert_eq!(limiter.check(&format!("user-{i}"), t), Decision::Allow);
        }
        assert_eq!(limiter.check("overflow", t), Decision::GlobalLimited);
        assert_eq!(limiter.check("overflow", t + GLOBAL_WINDOW), Decision::Allow);
    }

    #[test]
    fn stale_user_entries_are_pruned() {
        let limiter = RateLimiter::new();
        let t = Instant::now();
        let mut users = limiter.lock_users();
        for i in 0..USER_MAP_LIMIT + 1 {
            users.insert(format!("old-{i}"), t - Duration::from_secs(60));
        }
        drop(users);

        assert_eq!(limiter.check("fresh", t), Decision::Allow);
        let users = limiter.lock_users();
        assert!(users.len() <= USER_MAP_LIMIT);
        assert!(users.contains_key("fresh"));
        assert!(!users.contains_key("old-0"));
    }
}
