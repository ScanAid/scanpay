//! Who decides something only a manager may, and how they proved it is them
//! (slice 2f; ADR-018): with their own token on their own phone, after a
//! device step-up, or with their PIN at a till where a cashier is signed in.

use scanpay_tx::{
    Command, CommandError, CommandTx, Completed, Decision, HandlerFuture, SignedIn, Terminal,
    domain::Retail,
};
use sqlx::PgPool;
use uuid::Uuid;

use super::sale::refuse;

/// The till `sql` finds for `id`, when none of its devices is connected (slice
/// 2c), or why a command about it stops: `not_found` (also another
/// organization's) or `till_still_connected` (its own cashier, or a manager
/// standing there, still can).
pub(super) async fn disconnected_till(
    tx: &mut CommandTx<Retail>,
    sql: &'static str,
    id: Uuid,
    not_found: &'static str,
) -> Result<Result<Uuid, &'static str>, sqlx::Error> {
    let till: Option<(Uuid,)> = tx.fetch_optional(sqlx::query_as(sql).bind(id)).await?;
    let Some((till,)) = till else {
        return Ok(Err(not_found));
    };
    let connected: bool = tx
        .fetch_scalar(
            sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM shared.connected_tills_v1 WHERE till_id = $1)",
            )
            .bind(till),
        )
        .await?;
    Ok(if connected {
        Err("till_still_connected")
    } else {
        Ok(till)
    })
}

/// The member deciding.
#[derive(Debug, Clone, Copy)]
pub enum Decider<'a> {
    /// On their own phone: the command needs a step-up for its kind and key.
    Member(&'a SignedIn),
    /// At a till: shared has just checked their PIN there.
    AtTill(&'a Terminal),
}

impl<'a> From<&'a SignedIn> for Decider<'a> {
    fn from(member: &'a SignedIn) -> Self {
        Self::Member(member)
    }
}

impl<'a> From<&'a Terminal> for Decider<'a> {
    fn from(at_till: &'a Terminal) -> Self {
        Self::AtTill(at_till)
    }
}

impl Decider<'_> {
    pub(super) fn user_id(&self) -> Uuid {
        match self {
            Self::Member(member) => member.user_id(),
            Self::AtTill(at_till) => at_till.user_id(),
        }
    }

    /// What the decider adds to a command's fingerprint: at a till, the member,
    /// so another member's PIN with the same key is a different request;
    /// nothing with their own token, whose keys are already theirs, so a key
    /// stored before still matches its retry. The PIN is never part of it.
    pub(super) fn fingerprint(&self) -> String {
        match self {
            Self::Member(_) => String::new(),
            Self::AtTill(at_till) => format!("\nby:{}", at_till.user_id()),
        }
    }

    /// Runs `command` as this member, with `permission`. On their own phone a
    /// command that would succeed takes its step-up last (`step_up_required`
    /// without one), so any other refusal is given first and costs none.
    pub(super) async fn run<F>(
        self,
        pool: &PgPool,
        permission: &'static str,
        command: Command,
        handler: F,
    ) -> Result<Completed, CommandError>
    where
        F: for<'t> Fn(&'t mut CommandTx<Retail>) -> HandlerFuture<'t>
            + Clone
            + Send
            + Sync
            + 'static,
    {
        match self {
            Self::AtTill(at_till) => {
                CommandTx::run_terminal(pool, at_till, permission, command, handler).await
            }
            Self::Member(member) => {
                CommandTx::run_member(
                    pool,
                    member,
                    permission,
                    command,
                    move |tx: &mut CommandTx<Retail>| {
                        let handler = handler.clone();
                        Box::pin(async move {
                            let decided = handler(tx).await?;
                            if matches!(decided, Decision::Commit { .. })
                                && !tx.consume_step_up().await?
                            {
                                return refuse("step_up_required");
                            }
                            Ok(decided)
                        })
                    },
                )
                .await
            }
        }
    }
}
