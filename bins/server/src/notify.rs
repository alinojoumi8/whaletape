//! Where an alert goes: every place the reader connected and left turned on —
//! Telegram chats, Discord direct messages, the browser's own notifications.
//! The watchers, the screener and the flow hand a message here and never ask
//! which.

use std::sync::Arc;

use crate::api::{short_owner, ApiResult};
use crate::discord::Discord;
use crate::push::Push;
use crate::telegram::Telegram;

pub struct Notifier {
    pub telegram: Option<Arc<Telegram>>,
    pub discord: Option<Arc<Discord>>,
    pub push: Option<Arc<Push>>,
    /// Messages each browser may still be sent, by owner: the queues are
    /// shared, so no one browser's alerts, however many fire or however a page
    /// reports them, may hold up everyone else's.
    budget: std::sync::Mutex<std::collections::HashMap<String, (f64, std::time::Instant)>>,
}

/// Messages a browser may be sent at once, and how many more a minute after.
pub const BURST: f64 = 30.0;
pub const PER_MIN: f64 = 10.0;
/// Owners remembered before the full ones are let go.
const KEPT: usize = 20_000;

impl Notifier {
    /// One when at least one way of telling is set up on this server.
    pub fn new(telegram: Option<Arc<Telegram>>, discord: Option<Arc<Discord>>, push: Option<Arc<Push>>) -> Option<Arc<Self>> {
        (telegram.is_some() || discord.is_some() || push.is_some()).then(|| Arc::new(Self { telegram, discord, push, budget: Default::default() }))
    }

    /// Queue a message, written in each place's own hours, to every place this
    /// browser has turned on.
    pub async fn send_to_owner(&self, owner: &str, text: impl Fn(i32) -> String) {
        if !self.spend(owner) {
            tracing::warn!(owner = short_owner(owner), "nothing told: this browser was sent too many messages of late");
            return;
        }
        let mut told = false;
        if let Some(telegram) = &self.telegram {
            told |= telegram.send_to_owner(owner, &text).await;
        }
        if let Some(discord) = &self.discord {
            told |= discord.send_to_owner(owner, &text).await;
        }
        if let Some(push) = &self.push {
            told |= push.send_to_owner(owner, &text).await;
        }
        if !told {
            // Silence here is what makes a missing link hard to see: an alert
            // fires, nothing arrives, and no line says why.
            tracing::info!(owner = short_owner(owner), "nothing told: this browser has no place turned on to tell");
        }
    }

    /// Take one message from the owner's budget: false when it is spent.
    fn spend(&self, owner: &str) -> bool {
        let now = std::time::Instant::now();
        let mut budget = self.budget.lock().unwrap_or_else(|e| e.into_inner());
        if budget.len() > KEPT {
            budget.retain(|_, (left, at)| *left + at.elapsed().as_secs_f64() / 60.0 * PER_MIN < BURST);
        }
        let (left, at) = budget.entry(owner.to_string()).or_insert((BURST, now));
        *left = (*left + now.duration_since(*at).as_secs_f64() / 60.0 * PER_MIN).min(BURST);
        *at = now;
        if *left < 1.0 {
            return false;
        }
        *left -= 1.0;
        true
    }

    /// Whether this browser connected anywhere an alert can reach.
    pub async fn linked(&self, owner: &str) -> ApiResult<bool> {
        if let Some(telegram) = &self.telegram {
            if telegram.chats(owner).await?.iter().any(|c| !c.muted) {
                return Ok(true);
            }
        }
        if let Some(discord) = &self.discord {
            if discord.users(owner).await?.iter().any(|u| !u.muted) {
                return Ok(true);
            }
        }
        if let Some(push) = &self.push {
            if push.devices(owner).await?.iter().any(|d| !d.muted) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// What became of one message, for the status page's counts.
#[derive(Clone, Copy)]
pub enum Outcome {
    Sent,
    Failed,
    /// The place no longer exists (a push subscription the browser dropped).
    Expired,
}

/// Count one message on `channel` for today, UTC. A count that cannot be
/// written is only logged: it never holds up the next message.
pub async fn count(pool: &deadpool_postgres::Pool, channel: &str, outcome: Outcome) {
    let day = tradoor_store::now_ms().div_euclid(86_400_000) * 86_400_000;
    let column = match outcome {
        Outcome::Sent => "sent",
        Outcome::Failed => "failed",
        Outcome::Expired => "expired",
    };
    let sql = format!("INSERT INTO notify_sent (channel, day, {column}) VALUES ($1, $2, 1) ON CONFLICT (channel, day) DO UPDATE SET {column} = notify_sent.{column} + 1");
    let result = async {
        let client = pool.get().await?;
        client.execute(sql.as_str(), &[&channel, &day]).await?;
        anyhow::Ok(())
    };
    if let Err(e) = result.await {
        tracing::warn!(error = %e, channel, "counting a message sent");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_browser_told_too_often_waits_and_others_do_not() {
        let n = Notifier { telegram: None, discord: None, push: None, budget: Default::default() };
        let sent = (0..100).filter(|_| n.spend("abuser")).count();
        assert_eq!(sent, BURST as usize, "a burst, then nothing");
        assert!(n.spend("someone else"), "another browser keeps its own");
        // A minute later, a minute's worth more.
        n.budget.lock().unwrap().get_mut("abuser").unwrap().1 -= std::time::Duration::from_secs(60);
        assert_eq!((0..100).filter(|_| n.spend("abuser")).count(), PER_MIN as usize);
    }
}
