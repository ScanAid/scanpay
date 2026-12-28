//! Transit routes (V2, decided by Mwapsam 27 Dec 2026: a module inside
//! `retail`; Transit built before Fuel by owner override). A route is the
//! organization's, sold at any branch's till; it has 2 to 50 ordered stops,
//! each a name on that route, fixed when the route is created, because fares
//! and tickets point at them. A fare is the price of a journey forward
//! along one route, between two of its stops; trips and tickets are later
//! slices.

use std::collections::HashSet;

/// The longest route or stop name, in characters (the columns' CHECKs say
/// the same).
const NAME_MAX_CHARS: usize = 80;
/// A route's fewest and most stops.
const STOPS_MIN: usize = 2;
const STOPS_MAX: usize = 50;
/// The highest fare, in ngwee: K1,000,000.
const FARE_MAX_MINOR: i64 = 100_000_000;
/// A trip's most seats.
const SEATS_MAX: i16 = 200;
/// The longest cancel reason, in characters.
const REASON_MAX_CHARS: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TransitError {
    #[error("a route needs a name")]
    RouteNameRequired,
    #[error("a route name is at most 80 characters")]
    RouteNameTooLong,
    #[error("a route name can't contain a control character")]
    RouteNameHasControlCharacter,
    #[error("a stop needs a name")]
    StopNameRequired,
    #[error("a stop name is at most 80 characters")]
    StopNameTooLong,
    #[error("a stop name can't contain a control character")]
    StopNameHasControlCharacter,
    #[error("a route has 2 to 50 stops")]
    StopsCountInvalid,
    #[error("a route names each stop once")]
    StopsDuplicate,
    #[error("a stop is numbered 1 to 50 by its position on the route")]
    StopPositionInvalid,
    #[error("a journey goes forward: the origin stop comes before the destination")]
    StopsNotForward,
    #[error("a fare is 1 to 100,000,000 ngwee")]
    FareAmountInvalid,
    #[error("a trip has 1 to 200 seats")]
    SeatsInvalid,
    #[error("a seat is numbered 1 to 200")]
    SeatInvalid,
    #[error("give a reason")]
    ReasonRequired,
    #[error("a reason is at most 200 characters")]
    ReasonTooLong,
    #[error("a reason can't contain a control character")]
    ReasonInvalid,
}

impl TransitError {
    /// The API refusal code (400), stable for clients.
    pub fn code(self) -> &'static str {
        match self {
            Self::RouteNameRequired => "route_name_required",
            Self::RouteNameTooLong => "route_name_too_long",
            Self::RouteNameHasControlCharacter => "route_name_has_control_character",
            Self::StopNameRequired => "stop_name_required",
            Self::StopNameTooLong => "stop_name_too_long",
            Self::StopNameHasControlCharacter => "stop_name_has_control_character",
            Self::StopsCountInvalid => "stops_count_invalid",
            Self::StopsDuplicate => "stops_duplicate",
            Self::StopPositionInvalid => "stop_position_invalid",
            Self::StopsNotForward => "stops_not_forward",
            Self::FareAmountInvalid => "fare_amount_invalid",
            Self::SeatsInvalid => "seats_invalid",
            Self::SeatInvalid => "seat_invalid",
            Self::ReasonRequired => "reason_required",
            Self::ReasonTooLong => "reason_too_long",
            Self::ReasonInvalid => "reason_invalid",
        }
    }
}

/// Which name is being checked, for its refusals.
#[derive(Clone, Copy)]
enum NameOf {
    Route,
    Stop,
}

fn name(raw: &str, of: NameOf) -> Result<String, TransitError> {
    let trimmed = raw.trim();
    let (required, too_long, control) = match of {
        NameOf::Route => (
            TransitError::RouteNameRequired,
            TransitError::RouteNameTooLong,
            TransitError::RouteNameHasControlCharacter,
        ),
        NameOf::Stop => (
            TransitError::StopNameRequired,
            TransitError::StopNameTooLong,
            TransitError::StopNameHasControlCharacter,
        ),
    };
    if trimmed.chars().any(char::is_control) {
        return Err(control);
    }
    let length = trimmed.chars().count();
    if length == 0 {
        return Err(required);
    }
    if length > NAME_MAX_CHARS {
        return Err(too_long);
    }
    Ok(trimmed.to_owned())
}

/// A route's name, trimmed, 1 to 80 characters, no control characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteName(String);

impl RouteName {
    pub fn parse(raw: &str) -> Result<Self, TransitError> {
        name(raw, NameOf::Route).map(Self)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A route's stops in order: 2 to 50 names, each trimmed, 1 to 80
/// characters, none repeated ignoring case. (The command checks repeats
/// again in PostgreSQL, whose lowering the unique index uses.)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteStops(Vec<String>);

impl RouteStops {
    pub fn parse(raw: &[&str]) -> Result<Self, TransitError> {
        if !(STOPS_MIN..=STOPS_MAX).contains(&raw.len()) {
            return Err(TransitError::StopsCountInvalid);
        }
        let names = raw
            .iter()
            .map(|stop| name(stop, NameOf::Stop))
            .collect::<Result<Vec<_>, _>>()?;
        let mut seen = HashSet::new();
        if !names.iter().all(|n| seen.insert(n.to_lowercase())) {
            return Err(TransitError::StopsDuplicate);
        }
        Ok(Self(names))
    }

    pub fn names(&self) -> &[String] {
        &self.0
    }
}

/// A journey forward along a route: from stop `origin` to the later stop
/// `destination`, each numbered by its position (1 to 50). Whether the route
/// has that many stops is the command's check (`stop_not_on_route`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Leg {
    origin: i16,
    destination: i16,
}

impl Leg {
    pub fn parse(origin: i64, destination: i64) -> Result<Self, TransitError> {
        let position = |p: i64| {
            i16::try_from(p)
                .ok()
                .filter(|p| (1..=STOPS_MAX as i16).contains(p))
                .ok_or(TransitError::StopPositionInvalid)
        };
        let (origin, destination) = (position(origin)?, position(destination)?);
        if origin >= destination {
            return Err(TransitError::StopsNotForward);
        }
        Ok(Self {
            origin,
            destination,
        })
    }

    pub fn origin(self) -> i16 {
        self.origin
    }

    pub fn destination(self) -> i16 {
        self.destination
    }
}

/// A fare in ngwee: 1 to 100,000,000.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FareAmount(i64);

impl FareAmount {
    pub fn parse(minor: i64) -> Result<Self, TransitError> {
        if (1..=FARE_MAX_MINOR).contains(&minor) {
            Ok(Self(minor))
        } else {
            Err(TransitError::FareAmountInvalid)
        }
    }

    pub fn minor(self) -> i64 {
        self.0
    }
}

/// A trip's seats: 1 to 200.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seats(i16);

impl Seats {
    pub fn parse(seats: i64) -> Result<Self, TransitError> {
        i16::try_from(seats)
            .ok()
            .filter(|seats| (1..=SEATS_MAX).contains(seats))
            .map(Self)
            .ok_or(TransitError::SeatsInvalid)
    }

    pub fn count(self) -> i16 {
        self.0
    }
}

/// A seat's number on a trip whose seats are numbered: 1 to 200. Whether
/// the trip has that many seats is the command's check
/// (`seat_out_of_range`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SeatNo(i16);

impl SeatNo {
    pub fn parse(n: i64) -> Result<Self, TransitError> {
        i16::try_from(n)
            .ok()
            .filter(|n| (1..=SEATS_MAX).contains(n))
            .map(Self)
            .ok_or(TransitError::SeatInvalid)
    }

    pub fn number(self) -> i16 {
        self.0
    }
}

/// One ticket a sale asks for: a journey, and a seat on a trip whose seats
/// are numbered (none otherwise).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TicketRequest {
    leg: Leg,
    seat: Option<SeatNo>,
}

impl TicketRequest {
    pub fn new(leg: Leg, seat: Option<SeatNo>) -> Self {
        Self { leg, seat }
    }

    pub fn leg(self) -> Leg {
        self.leg
    }

    pub fn seat(self) -> Option<SeatNo> {
        self.seat
    }
}

/// Why a trip is cancelled: trimmed, 1 to 200 characters, no control
/// characters.
pub fn cancel_reason(raw: &str) -> Result<String, TransitError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(TransitError::ReasonRequired);
    }
    if trimmed.chars().count() > REASON_MAX_CHARS {
        return Err(TransitError::ReasonTooLong);
    }
    if trimmed.chars().any(char::is_control) {
        return Err(TransitError::ReasonInvalid);
    }
    Ok(trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_route_name_is_trimmed_required_and_at_most_80_characters() {
        assert_eq!(
            RouteName::parse("  Lusaka - Kitwe ").unwrap().as_str(),
            "Lusaka - Kitwe"
        );
        assert_eq!(RouteName::parse("  "), Err(TransitError::RouteNameRequired));
        assert!(RouteName::parse(&"é".repeat(80)).is_ok());
        assert_eq!(
            RouteName::parse(&"a".repeat(81)),
            Err(TransitError::RouteNameTooLong)
        );
        assert_eq!(
            RouteName::parse("L\n1"),
            Err(TransitError::RouteNameHasControlCharacter)
        );
    }

    #[test]
    fn a_route_has_2_to_50_stops_each_named_and_none_repeated() {
        let stops = RouteStops::parse(&[" Lusaka ", "Kabwe", "Kapiri Mposhi", "Kitwe"]).unwrap();
        assert_eq!(
            stops.names(),
            ["Lusaka", "Kabwe", "Kapiri Mposhi", "Kitwe"].map(String::from)
        );
        assert_eq!(
            RouteStops::parse(&["Lusaka"]),
            Err(TransitError::StopsCountInvalid)
        );
        let many: Vec<String> = (1..=51).map(|n| format!("Stop {n}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        assert_eq!(
            RouteStops::parse(&many),
            Err(TransitError::StopsCountInvalid)
        );
        assert!(RouteStops::parse(&many[..50]).is_ok());
        assert_eq!(
            RouteStops::parse(&["Lusaka", "Kabwe", " lusaka"]),
            Err(TransitError::StopsDuplicate)
        );
        assert_eq!(
            RouteStops::parse(&["Lusaka", " "]),
            Err(TransitError::StopNameRequired)
        );
        assert_eq!(
            RouteStops::parse(&["Lusaka", &"k".repeat(81)]),
            Err(TransitError::StopNameTooLong)
        );
        assert_eq!(
            RouteStops::parse(&["Lusaka", "Ka\u{7}bwe"]),
            Err(TransitError::StopNameHasControlCharacter)
        );
    }

    #[test]
    fn each_transit_error_has_a_stable_api_code() {
        for (err, code) in [
            (TransitError::RouteNameRequired, "route_name_required"),
            (TransitError::RouteNameTooLong, "route_name_too_long"),
            (
                TransitError::RouteNameHasControlCharacter,
                "route_name_has_control_character",
            ),
            (TransitError::StopNameRequired, "stop_name_required"),
            (TransitError::StopNameTooLong, "stop_name_too_long"),
            (
                TransitError::StopNameHasControlCharacter,
                "stop_name_has_control_character",
            ),
            (TransitError::StopsCountInvalid, "stops_count_invalid"),
            (TransitError::StopsDuplicate, "stops_duplicate"),
            (TransitError::StopPositionInvalid, "stop_position_invalid"),
            (TransitError::StopsNotForward, "stops_not_forward"),
            (TransitError::FareAmountInvalid, "fare_amount_invalid"),
            (TransitError::SeatsInvalid, "seats_invalid"),
            (TransitError::ReasonRequired, "reason_required"),
            (TransitError::ReasonTooLong, "reason_too_long"),
            (TransitError::ReasonInvalid, "reason_invalid"),
        ] {
            assert_eq!(err.code(), code);
        }
    }

    #[test]
    fn a_leg_goes_forward_between_stops_numbered_1_to_50() {
        let leg = Leg::parse(1, 4).unwrap();
        assert_eq!((leg.origin(), leg.destination()), (1, 4));
        assert!(Leg::parse(49, 50).is_ok());
        assert_eq!(Leg::parse(3, 3), Err(TransitError::StopsNotForward));
        assert_eq!(Leg::parse(4, 1), Err(TransitError::StopsNotForward));
        assert_eq!(Leg::parse(0, 2), Err(TransitError::StopPositionInvalid));
        assert_eq!(Leg::parse(1, 51), Err(TransitError::StopPositionInvalid));
        assert_eq!(
            Leg::parse(-1, i64::MAX),
            Err(TransitError::StopPositionInvalid)
        );
    }

    #[test]
    fn a_fare_is_1_to_100_million_ngwee() {
        assert_eq!(FareAmount::parse(15_000).unwrap().minor(), 15_000);
        assert!(FareAmount::parse(1).is_ok());
        assert!(FareAmount::parse(100_000_000).is_ok());
        assert_eq!(FareAmount::parse(0), Err(TransitError::FareAmountInvalid));
        assert_eq!(FareAmount::parse(-5), Err(TransitError::FareAmountInvalid));
        assert_eq!(
            FareAmount::parse(100_000_001),
            Err(TransitError::FareAmountInvalid)
        );
    }

    #[test]
    fn a_trip_has_1_to_200_seats() {
        assert_eq!(Seats::parse(65).unwrap().count(), 65);
        assert!(Seats::parse(1).is_ok());
        assert!(Seats::parse(200).is_ok());
        assert_eq!(Seats::parse(0), Err(TransitError::SeatsInvalid));
        assert_eq!(Seats::parse(201), Err(TransitError::SeatsInvalid));
        assert_eq!(Seats::parse(-1), Err(TransitError::SeatsInvalid));
    }

    #[test]
    fn a_cancel_reason_is_trimmed_required_and_at_most_200_characters() {
        assert_eq!(
            cancel_reason("  bus broke down ").unwrap(),
            "bus broke down"
        );
        assert_eq!(cancel_reason("   "), Err(TransitError::ReasonRequired));
        assert!(cancel_reason(&"é".repeat(200)).is_ok());
        assert_eq!(
            cancel_reason(&"a".repeat(201)),
            Err(TransitError::ReasonTooLong)
        );
        assert_eq!(
            cancel_reason("no\ndriver"),
            Err(TransitError::ReasonInvalid)
        );
    }
}
