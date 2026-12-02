//! Password policy, Argon2id hashing and failed-attempt lockout.

use anyhow::{Result, anyhow};
use argon2::Argon2;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString, rand_core::OsRng};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const MIN_PASSWORD_LEN: usize = 12;

pub fn check_password_policy(pw: &str) -> Result<()> {
    if pw.chars().count() < MIN_PASSWORD_LEN {
        return Err(anyhow!("password must be at least {MIN_PASSWORD_LEN} characters"));
    }
    Ok(())
}

pub fn hash_password(pw: &str) -> Result<String> {
    check_password_policy(pw)?;
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(pw.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| anyhow!("hashing failed: {e}"))
}

pub fn verify_password(pw: &str, phc: &str) -> bool {
    match PasswordHash::new(phc) {
        Ok(h) => Argon2::default().verify_password(pw.as_bytes(), &h).is_ok(),
        Err(_) => false,
    }
}

/// Constant-ish time username compare (avoid leaking length is unnecessary on a LAN, but cheap).
fn eq_ct(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut diff = (a.len() ^ b.len()) as u8;
    for i in 0..a.len().min(b.len()) {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

#[derive(Debug, PartialEq, Eq)]
pub enum AuthOutcome {
    Accepted,
    Rejected,
    LockedOut(Duration),
}

struct LockState {
    failures: u32,
    locked_until: Option<Instant>,
}

/// Global lockout: `max_failures` consecutive failures lock *all* logins for `lockout`.
/// (Global rather than per-IP: there is exactly one account and one slot.)
pub struct Authenticator {
    username: String,
    hash: String,
    max_failures: u32,
    lockout: Duration,
    state: Mutex<LockState>,
}

impl Authenticator {
    pub fn new(username: String, hash: String, max_failures: u32, lockout: Duration) -> Self {
        Self { username, hash, max_failures, lockout, state: Mutex::new(LockState { failures: 0, locked_until: None }) }
    }

    pub fn locked_for(&self) -> Option<Duration> {
        let mut s = self.state.lock().unwrap();
        match s.locked_until {
            Some(t) if t > Instant::now() => Some(t - Instant::now()),
            Some(_) => {
                s.locked_until = None;
                s.failures = 0;
                None
            }
            None => None,
        }
    }

    /// Blocking (Argon2 is CPU heavy): call from `spawn_blocking`.
    pub fn check(&self, user: &str, password: &str) -> AuthOutcome {
        if let Some(d) = self.locked_for() {
            return AuthOutcome::LockedOut(d);
        }
        // Always run the hash so timing does not reveal whether the username matched.
        let pw_ok = verify_password(password, &self.hash);
        let ok = pw_ok & eq_ct(user, &self.username);
        let mut s = self.state.lock().unwrap();
        if ok {
            s.failures = 0;
            AuthOutcome::Accepted
        } else {
            s.failures += 1;
            if s.failures >= self.max_failures {
                s.locked_until = Some(Instant::now() + self.lockout);
                return AuthOutcome::LockedOut(self.lockout);
            }
            AuthOutcome::Rejected
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth() -> Authenticator {
        Authenticator::new("alice".into(), hash_password("correct horse battery").unwrap(), 5, Duration::from_secs(60))
    }

    #[test]
    fn policy_rejects_short() {
        assert!(check_password_policy("short").is_err());
        assert!(check_password_policy("exactly12chr").is_ok());
        assert!(hash_password("short").is_err());
    }

    #[test]
    fn accepts_correct_credentials() {
        assert_eq!(auth().check("alice", "correct horse battery"), AuthOutcome::Accepted);
    }

    #[test]
    fn wrong_password_and_wrong_user_rejected() {
        let a = auth();
        assert_eq!(a.check("alice", "wrong password!!"), AuthOutcome::Rejected);
        assert_eq!(a.check("mallory", "correct horse battery"), AuthOutcome::Rejected);
    }

    #[test]
    fn locks_out_after_five_failures_even_with_right_password() {
        let a = auth();
        for i in 0..4 {
            assert_eq!(a.check("alice", "nope nope nope!"), AuthOutcome::Rejected, "attempt {i}");
        }
        assert!(matches!(a.check("alice", "nope nope nope!"), AuthOutcome::LockedOut(_)));
        assert!(matches!(a.check("alice", "correct horse battery"), AuthOutcome::LockedOut(_)));
    }

    #[test]
    fn success_resets_counter() {
        let a = auth();
        for _ in 0..4 {
            a.check("alice", "bad bad bad bad");
        }
        assert_eq!(a.check("alice", "correct horse battery"), AuthOutcome::Accepted);
        for _ in 0..4 {
            assert_eq!(a.check("alice", "bad bad bad bad"), AuthOutcome::Rejected);
        }
    }

    #[test]
    fn lockout_expires() {
        let a = Authenticator::new("u".into(), hash_password("correct horse battery").unwrap(), 1, Duration::from_millis(50));
        assert!(matches!(a.check("u", "x"), AuthOutcome::LockedOut(_)));
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(a.check("u", "correct horse battery"), AuthOutcome::Accepted);
    }
}
