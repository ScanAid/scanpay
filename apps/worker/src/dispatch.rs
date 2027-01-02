//! The worker's outbox loop: which consumer handles which event, and the
//! loop that delivers due events until shutdown (04 §8.0.6; decided 18 Dec
//! 2026). The mechanics are shared's (`scanpay_shared::db::outbox`); each
//! consumer is its domain's.

use std::{
    future::{Future, poll_fn},
    pin::{Pin, pin},
    task::Poll,
    time::Duration,
};

use scanpay_shared::db::outbox::{Consumer, dispatch_one};
use sqlx::PgPool;
use tracing::error;

/// Every consumer, by event type and version.
pub fn consumers() -> Vec<Consumer> {
    vec![
        Consumer {
            event_type: "organization.created",
            event_version: 1,
            name: "organization.founding_membership",
            consume: scanpay_organization::consumers::organization_created,
        },
        Consumer {
            event_type: "founding_claim.accepted",
            event_version: 1,
            name: "organization.founding_membership",
            consume: scanpay_organization::consumers::founding_claim_accepted,
        },
        Consumer {
            event_type: "membership.status_changed",
            event_version: 1,
            name: "shared.end_member_cashier_sessions",
            consume: scanpay_shared::consumers::membership_changed,
        },
        Consumer {
            event_type: "membership.role_changed",
            event_version: 1,
            name: "shared.end_member_cashier_sessions",
            consume: scanpay_shared::consumers::membership_changed,
        },
        Consumer {
            event_type: "owner_action.approved",
            event_version: 1,
            name: "organization.apply_owner_action",
            consume: scanpay_organization::consumers::owner_action_approved,
        },
        Consumer {
            event_type: "owner_action.ended",
            event_version: 1,
            name: "shared.end_owner_action",
            consume: scanpay_shared::consumers::owner_action_ended,
        },
        Consumer {
            event_type: "till_session.variance_held",
            event_version: 1,
            name: "workflow.request_variance_approval",
            consume: scanpay_workflow::consumers::till_session_variance_held,
        },
        Consumer {
            event_type: "till_session.variance_cleared",
            event_version: 1,
            name: "workflow.supersede_variance_approval",
            consume: scanpay_workflow::consumers::till_session_variance_cleared,
        },
        Consumer {
            event_type: "approval.decided",
            event_version: 1,
            // Also records cash refund decisions (Phase 2); the name is a label.
            name: "retail.close_approved_variance",
            consume: scanpay_retail::consumers::approval_decided,
        },
        Consumer {
            event_type: "approval.decided",
            event_version: 1,
            name: "organization.apply_role_change",
            consume: scanpay_organization::consumers::approval_decided,
        },
        Consumer {
            event_type: "role_change.requested",
            event_version: 1,
            name: "workflow.request_role_change_approval",
            consume: scanpay_workflow::consumers::role_change_requested,
        },
        Consumer {
            event_type: "role_change.withdrawn",
            event_version: 1,
            name: "workflow.supersede_role_change_approval",
            consume: scanpay_workflow::consumers::role_change_withdrawn,
        },
        Consumer {
            event_type: "role_change.expired",
            event_version: 1,
            name: "workflow.supersede_expired_role_change",
            consume: scanpay_workflow::consumers::role_change_withdrawn,
        },
        Consumer {
            event_type: "cash_refund.requested",
            event_version: 1,
            name: "workflow.request_refund_approval",
            consume: scanpay_workflow::consumers::cash_refund_requested,
        },
        Consumer {
            event_type: "ticket_refund.requested",
            event_version: 1,
            name: "workflow.request_ticket_refund_approval",
            consume: scanpay_workflow::consumers::ticket_refund_requested,
        },
        Consumer {
            event_type: "bill_refund.requested",
            event_version: 1,
            name: "workflow.request_bill_refund_approval",
            consume: scanpay_workflow::consumers::bill_refund_requested,
        },
        Consumer {
            event_type: "pos_sale.completed",
            event_version: 1,
            name: "retail.count_in_reports",
            consume: scanpay_retail::consumers::count_in_reports,
        },
        Consumer {
            event_type: "return.authorized",
            event_version: 1,
            name: "retail.count_in_reports",
            consume: scanpay_retail::consumers::count_in_reports,
        },
        Consumer {
            event_type: "cash_refund.executed",
            event_version: 1,
            name: "retail.count_in_reports",
            consume: scanpay_retail::consumers::count_in_reports,
        },
        Consumer {
            event_type: "restaurant_bill.completed",
            event_version: 1,
            name: "retail.count_in_reports",
            consume: scanpay_retail::consumers::count_in_reports,
        },
        Consumer {
            event_type: "transit_ticket_sale.completed",
            event_version: 1,
            name: "retail.count_in_reports",
            consume: scanpay_retail::consumers::count_in_reports,
        },
        Consumer {
            event_type: "ticket_refund.executed",
            event_version: 1,
            name: "retail.count_in_reports",
            consume: scanpay_retail::consumers::count_in_reports,
        },
        Consumer {
            event_type: "bill_refund.executed",
            event_version: 1,
            name: "retail.count_in_reports",
            consume: scanpay_retail::consumers::count_in_reports,
        },
    ]
}

/// How long the loop waits when nothing is due (Proposed).
pub const IDLE_POLL: Duration = Duration::from_secs(1);

/// Delivers due events until `shutdown` resolves. The event in hand is
/// finished first, so no outbox row is left half-dispatched.
pub async fn run(pool: &PgPool, consumers: &[Consumer], shutdown: impl Future<Output = ()>) {
    let mut shutdown = pin!(shutdown);
    loop {
        // Checked between events only: a delivery is never cut off midway.
        if resolved(shutdown.as_mut()).await {
            return;
        }
        let idle = match dispatch_one(pool, consumers).await {
            Ok(Some(_)) => false,
            Ok(None) => true,
            Err(err) => {
                error!(
                    sqlstate = err
                        .as_database_error()
                        .and_then(|e| e.code())
                        .as_deref()
                        .unwrap_or("none"),
                    "outbox dispatch failed"
                );
                true
            }
        };
        if idle {
            tokio::select! {
                biased;
                () = shutdown.as_mut() => return,
                () = tokio::time::sleep(IDLE_POLL) => {}
            }
        }
    }
}

/// Whether `future` has resolved, without waiting for it.
async fn resolved<F: Future<Output = ()>>(mut future: Pin<&mut F>) -> bool {
    poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx).is_ready())).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use scanpay_shared::{
        db,
        db::outbox::dispatch_one,
        domain::{
            NewOrganization,
            registration::{Registration, Tpin},
        },
    };
    use scanpay_tx::{Outcome, authenticate, testing};
    use scanpay_types::PhoneE164;
    use uuid::Uuid;

    #[tokio::test]
    async fn usr_01_a_registered_business_gets_the_owner_who_accepts_its_claim() {
        let options = testing::database("scanpay_worker_dispatch_test").await;
        let staff = testing::seed_user(&options, 1).await;
        testing::seed_staff_grant(&options, staff.user_id, "register_business").await;
        let owner = testing::seed_user(&options, 2).await;
        let app = testing::app_pool(&options, 2).await;
        let staff_in = authenticate(&app, &staff.token).await.unwrap().unwrap();
        let created = db::create_organization(
            &app,
            &staff_in,
            "0193b3a0-0000-7000-8000-000000000001".parse().unwrap(),
            "req-e2e",
            &Registration::new(
                NewOrganization::parse("Kabwe Traders Ltd", None).unwrap(),
                PhoneE164::parse(&testing::seeded_phone(2)).unwrap(),
                Tpin::parse("1002003004").unwrap(),
            ),
        )
        .await
        .unwrap();
        let Outcome::Succeeded(result) = created.outcome else {
            panic!("{created:?}")
        };
        let org: Uuid = result["organization_id"].as_str().unwrap().parse().unwrap();
        let claim: Uuid = result["founding_claim_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();

        let worker = testing::worker_pool(&options, 3).await;
        let consumers = consumers();
        while dispatch_one(&worker, &consumers).await.unwrap().is_some() {}
        let mut su = <sqlx::PgConnection as sqlx::Connection>::connect_with(&options)
            .await
            .unwrap();
        let members: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM organization.memberships WHERE organization_id = $1",
        )
        .bind(org)
        .fetch_one(&mut su)
        .await
        .unwrap();
        assert_eq!(members, 0, "registration alone makes no one a member");

        let owner_in = authenticate(&app, &owner.token).await.unwrap().unwrap();
        db::accept_founding_claim(
            &app,
            &owner_in,
            "0193b3a0-0000-7000-8000-000000000002".parse().unwrap(),
            "req-e2e-accept",
            claim,
        )
        .await
        .unwrap();
        let mut delivered = 0;
        while dispatch_one(&worker, &consumers).await.unwrap().is_some() {
            delivered += 1;
        }
        assert_eq!(
            delivered, 2,
            "founding_claim.accepted, then membership.activated"
        );
        let found: (Uuid, String, String) = sqlx::query_as(
            "SELECT user_id, role_code, status FROM organization.memberships \
             WHERE organization_id = $1",
        )
        .bind(org)
        .fetch_one(&mut su)
        .await
        .unwrap();
        assert_eq!(found, (owner.user_id, "owner".into(), "active".into()));
        let pending: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM shared.outbox_events \
             WHERE organization_id = $1 AND published_at IS NULL",
        )
        .bind(org)
        .fetch_one(&mut su)
        .await
        .unwrap();
        assert_eq!(pending, 0);
    }

    /// Slice S, end to end: staff ask, a second one approves, organization
    /// suspends the Owner and shared closes the action.
    #[tokio::test]
    async fn slice_s_an_approved_suspension_is_carried_out_and_closed() {
        use scanpay_shared::domain::{owner_action::OwnerActionRequest, registration::EndReason};

        let options = testing::database("scanpay_worker_owner_actions_test").await;
        let app = testing::app_pool(&options, 2).await;
        let owners = [
            testing::seed_user(&options, 1).await,
            testing::seed_user(&options, 2).await,
        ];
        let org = testing::seed_organization(&options, owners[0].user_id, "active").await;
        testing::seed_member(&options, org, owners[1].user_id, "owner", "active").await;
        let mut staff = Vec::new();
        for n in [3, 4] {
            let seeded = testing::seed_user(&options, n).await;
            testing::seed_staff_grant(&options, seeded.user_id, "manage_owners").await;
            staff.push(authenticate(&app, &seeded.token).await.unwrap().unwrap());
        }
        let key = || Uuid::now_v7().to_string().parse().unwrap();
        let reason = EndReason::parse("asked by the other Owner").unwrap();
        let owner = owners[0].user_id;
        let check = "document_and_call_back";
        let request = OwnerActionRequest::new(owner, "suspend", None, check, &reason).unwrap();
        let (one, two) = (&staff[0], &staff[1]);
        db::request_owner_action(&app, one, key(), "req", org.as_uuid(), &request)
            .await
            .unwrap();
        let action = db::owner_actions(&app, one).await.unwrap()[0].owner_action_id;
        db::approve_owner_action(&app, two, key(), "req", action)
            .await
            .unwrap();
        let active = async || {
            let owners = db::organization_owners(&app, one, org.as_uuid()).await;
            owners.unwrap().owners.len()
        };
        assert_eq!(active().await, 2, "approved, not yet carried out");

        let worker = testing::worker_pool(&options, 3).await;
        let consumers = consumers();
        while dispatch_one(&worker, &consumers).await.unwrap().is_some() {}
        assert_eq!(active().await, 1);
        let action = &db::owner_actions(&app, one).await.unwrap()[0];
        assert_eq!(action.status, "applied");
        assert!(action.ended_at.is_some());
    }

    #[tokio::test]
    async fn the_loop_stops_when_shutdown_resolves() {
        let options = testing::database("scanpay_worker_loop_test").await;
        let worker = testing::worker_pool(&options, 2).await;
        tokio::time::timeout(
            Duration::from_secs(5),
            run(&worker, &consumers(), std::future::ready(())),
        )
        .await
        .expect("the loop returned");
    }

    #[test]
    fn an_accepted_founding_claim_has_exactly_one_consumer_and_created_v2_none() {
        let consumers = consumers();
        let matching = |kind: &str, version: i32| -> Vec<&str> {
            consumers
                .iter()
                .filter(|c| c.event_type == kind && c.event_version == version)
                .map(|c| c.name)
                .collect()
        };
        assert_eq!(
            matching("founding_claim.accepted", 1),
            ["organization.founding_membership"]
        );
        assert!(matching("organization.created", 2).is_empty());
    }

    #[test]
    fn organization_created_v1_has_exactly_one_consumer() {
        let consumers = consumers();
        let matching: Vec<&str> = consumers
            .iter()
            .filter(|c| c.event_type == "organization.created" && c.event_version == 1)
            .map(|c| c.name)
            .collect();
        assert_eq!(matching, ["organization.founding_membership"]);
    }

    #[test]
    fn membership_changes_reach_shareds_cashier_session_consumer() {
        let consumers = consumers();
        for kind in ["membership.status_changed", "membership.role_changed"] {
            let matching: Vec<&str> = consumers
                .iter()
                .filter(|c| c.event_type == kind && c.event_version == 1)
                .map(|c| c.name)
                .collect();
            assert_eq!(matching, ["shared.end_member_cashier_sessions"], "{kind}");
        }
    }

    #[test]
    fn a_held_variance_reaches_workflow_and_its_decision_reaches_retail() {
        let consumers = consumers();
        for (kind, name) in [
            (
                "till_session.variance_held",
                "workflow.request_variance_approval",
            ),
            ("approval.decided", "retail.close_approved_variance"),
            (
                "till_session.variance_cleared",
                "workflow.supersede_variance_approval",
            ),
        ] {
            let matching: Vec<&str> = consumers
                .iter()
                .filter(|c| c.event_type == kind && c.event_version == 1)
                .map(|c| c.name)
                .collect();
            assert!(matching.contains(&name), "{kind}: {matching:?}");
        }
    }

    #[test]
    fn a_role_change_request_reaches_workflow_and_its_decision_reaches_organization() {
        let consumers = consumers();
        for (kind, expected) in [
            (
                "role_change.requested",
                &["workflow.request_role_change_approval"][..],
            ),
            (
                "role_change.withdrawn",
                &["workflow.supersede_role_change_approval"][..],
            ),
            (
                "role_change.expired",
                &["workflow.supersede_expired_role_change"][..],
            ),
            (
                "approval.decided",
                &[
                    "retail.close_approved_variance",
                    "organization.apply_role_change",
                ][..],
            ),
        ] {
            let matching: Vec<&str> = consumers
                .iter()
                .filter(|c| c.event_type == kind && c.event_version == 1)
                .map(|c| c.name)
                .collect();
            assert_eq!(matching, expected, "{kind}");
        }
    }

    #[test]
    fn sales_returns_refunds_bills_and_transit_tickets_reach_retails_report_totals() {
        let consumers = consumers();
        for kind in [
            "pos_sale.completed",
            "return.authorized",
            "cash_refund.executed",
            "restaurant_bill.completed",
            "transit_ticket_sale.completed",
            "ticket_refund.executed",
            "bill_refund.executed",
        ] {
            let matching: Vec<&str> = consumers
                .iter()
                .filter(|c| c.event_type == kind && c.event_version == 1)
                .map(|c| c.name)
                .collect();
            assert_eq!(matching, ["retail.count_in_reports"], "{kind}");
        }
    }

    #[test]
    fn a_refund_request_reaches_workflow() {
        let matching: Vec<&str> = consumers()
            .iter()
            .filter(|c| c.event_type == "cash_refund.requested" && c.event_version == 1)
            .map(|c| c.name)
            .collect();
        assert_eq!(matching, ["workflow.request_refund_approval"]);
    }

    #[test]
    fn v2_a_ticket_refund_request_reaches_workflow() {
        let matching: Vec<&str> = consumers()
            .iter()
            .filter(|c| c.event_type == "ticket_refund.requested" && c.event_version == 1)
            .map(|c| c.name)
            .collect();
        assert_eq!(matching, ["workflow.request_ticket_refund_approval"]);
    }

    #[test]
    fn v5_a_bill_refund_request_reaches_workflow() {
        let matching: Vec<&str> = consumers()
            .iter()
            .filter(|c| c.event_type == "bill_refund.requested" && c.event_version == 1)
            .map(|c| c.name)
            .collect();
        assert_eq!(matching, ["workflow.request_bill_refund_approval"]);
    }
}
