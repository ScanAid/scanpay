//! Pure domain logic for `organization`: types, state machines, policy rules. No I/O.

pub mod team;

use scanpay_types::{OrganizationId, Product};
use serde_json::Value;
use uuid::Uuid;

/// `organization.created` (v1) as organization consumes it (CR-3): the event
/// that makes the founder the organization's first Owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrganizationCreated {
    event_id: Uuid,
    organization_id: OrganizationId,
    founding_user_id: Uuid,
    product: Product,
    correlation_id: String,
}

/// The event's payload is not `organization.created` v1.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("organization.created payload is malformed")]
pub struct MalformedEvent;

impl OrganizationCreated {
    /// From the outbox envelope's event id and correlation id, and its
    /// payload `{organization_id, founding_user_id, product}`. An event
    /// written before the product existed has none and is a Retail
    /// organization; a product that is present must be one of the four.
    pub fn from_event(
        event_id: Uuid,
        payload: &Value,
        correlation_id: &str,
    ) -> Result<Self, MalformedEvent> {
        let uuid = |field: &str| -> Result<Uuid, MalformedEvent> {
            payload
                .get(field)
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<Uuid>().ok())
                .filter(|id| !id.is_nil())
                .ok_or(MalformedEvent)
        };
        if event_id.is_nil() {
            return Err(MalformedEvent);
        }
        let product = match payload.get("product") {
            None => Product::Retail,
            Some(value) => value
                .as_str()
                .and_then(|name| Product::parse(name).ok())
                .ok_or(MalformedEvent)?,
        };
        Ok(Self {
            event_id,
            organization_id: OrganizationId::try_from(uuid("organization_id")?)
                .map_err(|_| MalformedEvent)?,
            founding_user_id: uuid("founding_user_id")?,
            product,
            correlation_id: correlation_id.to_owned(),
        })
    }

    pub fn event_id(&self) -> Uuid {
        self.event_id
    }

    pub fn organization_id(&self) -> OrganizationId {
        self.organization_id
    }

    pub fn founding_user_id(&self) -> Uuid {
        self.founding_user_id
    }

    pub fn product(&self) -> Product {
        self.product
    }

    pub fn correlation_id(&self) -> &str {
        &self.correlation_id
    }

    /// The command's canonical form for its fingerprint (version 1): the
    /// organization id then the founder id, as raw bytes, then the product's
    /// name unless it is Retail, so an event consumed before the product
    /// existed redelivers with the fingerprint it was stored under.
    pub fn canonical(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(48);
        bytes.extend_from_slice(self.organization_id.as_uuid().as_bytes());
        bytes.extend_from_slice(self.founding_user_id.as_bytes());
        if self.product != Product::Retail {
            bytes.extend_from_slice(self.product.as_str().as_bytes());
        }
        bytes
    }
}

/// A membership's status (Organization 0.4 §3.2), backed by the database
/// trigger that enforces the same transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MembershipStatus {
    Active,
    Suspended,
    Revoked,
    Departed,
}

impl MembershipStatus {
    pub fn code(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Suspended => "suspended",
            Self::Revoked => "revoked",
            Self::Departed => "departed",
        }
    }

    /// 0.4 §5.2. Revoked and departed are final: rejoining is a new
    /// membership.
    pub fn can_move_to(self, to: Self) -> bool {
        use MembershipStatus::{Active, Departed, Revoked, Suspended};
        matches!(
            (self, to),
            (Active, Suspended | Revoked | Departed) | (Suspended, Active | Revoked | Departed)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const EVENT: &str = "0193b3a0-0000-7000-8000-000000000001";
    const ORG: &str = "0193b3a0-0000-7000-8000-000000000002";
    const FOUNDER: &str = "0193b3a0-0000-7000-8000-000000000003";

    fn event() -> Uuid {
        EVENT.parse().unwrap()
    }

    #[test]
    fn organization_created_reads_the_organization_and_its_founder() {
        let created = OrganizationCreated::from_event(
            event(),
            &json!({ "organization_id": ORG, "founding_user_id": FOUNDER }),
            "req-1",
        )
        .unwrap();
        assert_eq!(created.event_id(), event());
        assert_eq!(created.organization_id().to_string(), ORG);
        assert_eq!(created.founding_user_id().to_string(), FOUNDER);
        assert_eq!(created.correlation_id(), "req-1");
    }

    #[test]
    fn a_missing_malformed_or_nil_id_is_refused() {
        let nil = Uuid::nil().to_string();
        for payload in [
            json!({ "founding_user_id": FOUNDER }),
            json!({ "organization_id": ORG }),
            json!({ "organization_id": "not-a-uuid", "founding_user_id": FOUNDER }),
            json!({ "organization_id": ORG, "founding_user_id": 7 }),
            json!({ "organization_id": nil, "founding_user_id": FOUNDER }),
            json!({ "organization_id": ORG, "founding_user_id": nil }),
            json!("organization.created"),
        ] {
            assert_eq!(
                OrganizationCreated::from_event(event(), &payload, "req-1"),
                Err(MalformedEvent),
                "{payload}"
            );
        }
        let payload = json!({ "organization_id": ORG, "founding_user_id": FOUNDER });
        assert_eq!(
            OrganizationCreated::from_event(Uuid::nil(), &payload, "req-1"),
            Err(MalformedEvent),
            "nil event id"
        );
    }

    #[test]
    fn the_canonical_form_is_the_organization_then_the_founder() {
        let created = OrganizationCreated::from_event(
            event(),
            &json!({ "organization_id": ORG, "founding_user_id": FOUNDER }),
            "req-1",
        )
        .unwrap();
        let org: Uuid = ORG.parse().unwrap();
        let founder: Uuid = FOUNDER.parse().unwrap();
        assert_eq!(
            created.canonical(),
            [org.as_bytes().as_slice(), founder.as_bytes().as_slice()].concat()
        );
    }

    #[test]
    fn an_event_without_a_product_is_a_retail_organization() {
        // Events written before the product existed carry none.
        let created = OrganizationCreated::from_event(
            event(),
            &json!({ "organization_id": ORG, "founding_user_id": FOUNDER }),
            "req-1",
        )
        .unwrap();
        assert_eq!(created.product(), Product::Retail);
    }

    #[test]
    fn the_event_names_the_product_the_organization_runs() {
        for (name, product) in [
            ("retail", Product::Retail),
            ("restaurant", Product::Restaurant),
            ("fuel", Product::Fuel),
            ("transit", Product::Transit),
        ] {
            let created = OrganizationCreated::from_event(
                event(),
                &json!({ "organization_id": ORG, "founding_user_id": FOUNDER, "product": name }),
                "req-1",
            )
            .unwrap();
            assert_eq!(created.product(), product, "{name}");
        }
    }

    #[test]
    fn an_unknown_or_mistyped_product_is_refused() {
        for bad in [
            json!("bar"),
            json!("Retail"),
            json!(""),
            json!(7),
            json!(null),
        ] {
            let payload =
                json!({ "organization_id": ORG, "founding_user_id": FOUNDER, "product": bad });
            assert_eq!(
                OrganizationCreated::from_event(event(), &payload, "req-1"),
                Err(MalformedEvent),
                "{payload}"
            );
        }
    }

    #[test]
    fn a_non_retail_product_changes_the_canonical_form_and_retail_does_not() {
        // An already-consumed retail event redelivered must still match its
        // stored fingerprint.
        let build = |product: Option<&str>| {
            let mut payload = json!({ "organization_id": ORG, "founding_user_id": FOUNDER });
            if let Some(name) = product {
                payload["product"] = json!(name);
            }
            OrganizationCreated::from_event(event(), &payload, "req-1").unwrap()
        };
        assert_eq!(build(None).canonical(), build(Some("retail")).canonical());
        assert_ne!(
            build(None).canonical(),
            build(Some("restaurant")).canonical()
        );
        assert_ne!(
            build(Some("restaurant")).canonical(),
            build(Some("fuel")).canonical()
        );
    }

    #[test]
    fn membership_status_moves_only_as_section_5_2_allows() {
        use MembershipStatus::{Active, Departed, Revoked, Suspended};
        let all = [Active, Suspended, Revoked, Departed];
        let allowed = [
            (Active, Suspended),
            (Active, Revoked),
            (Active, Departed),
            (Suspended, Active),
            (Suspended, Revoked),
            (Suspended, Departed),
        ];
        for from in all {
            for to in all {
                assert_eq!(
                    from.can_move_to(to),
                    allowed.contains(&(from, to)),
                    "{} -> {}",
                    from.code(),
                    to.code()
                );
            }
        }
    }
}
