pub mod match_state;
pub mod pending;
pub mod player;
pub mod room;
pub mod round;
pub mod settlement;
pub mod wall;

pub use match_state::MatchState;
pub use pending::{
    ClaimResponse, ClaimWindowAction, ContinueActionState, LastActionContext, PendingAction,
    PendingTimeout, PlayerMultiplierSelectionAction, RobKongWindowAction,
    pending_action_response_seat,
};
pub use player::{
    DisplayMeldOrientation, DisplayMeldState, DisplayMeldTileState, PlayerRoundState, SeatState,
};
pub use room::RoomState;
pub use round::{
    DiscardEventState, KongTrackerEntry, RoundScoreTrackers, RoundState, RuleRuntimeState,
    TABLE_EVENT_ADD_KONG, TABLE_EVENT_CHOW, TABLE_EVENT_CONCEALED_KONG, TABLE_EVENT_EXPOSED_KONG,
    TABLE_EVENT_HAND_CUT, TABLE_EVENT_PUNG, TABLE_EVENT_TSUMOGIRI, TableEventState,
};
pub use settlement::{
    RoundSettlement, SettlementFanBreakdownEntry, SettlementKongScoreDetailEntry,
    SettlementScoreDelta,
};
pub use wall::WallState;

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

use crate::core::error::EngineError;
use crate::core::ids::Seat;

pub(crate) fn object<'a>(
    value: &'a Value,
    context: &str,
) -> Result<&'a serde_json::Map<String, Value>, EngineError> {
    value
        .as_object()
        .ok_or_else(|| EngineError::decode(format!("{context} should be an object")))
}

pub(crate) fn array<'a>(value: &'a Value, context: &str) -> Result<&'a [Value], EngineError> {
    value
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| EngineError::decode(format!("{context} should be an array")))
}

pub(crate) fn string_opt(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(ToString::to_string)
}

pub(crate) fn bool_or(value: &Value, key: &str, default: bool) -> bool {
    value.get(key).and_then(Value::as_bool).unwrap_or(default)
}

pub(crate) fn usize_or(value: &Value, key: &str, default: usize) -> usize {
    value
        .get(key)
        .and_then(Value::as_u64)
        .map(|value| value as usize)
        .unwrap_or(default)
}

pub(crate) fn usize_opt(value: &Value, key: &str) -> Option<usize> {
    value
        .get(key)
        .and_then(Value::as_u64)
        .map(|value| value as usize)
}

pub(crate) fn i64_opt(value: &Value, key: &str) -> Option<i64> {
    value.get(key).and_then(Value::as_i64)
}

pub(crate) fn seat_vec(value: Option<&Value>) -> Vec<Seat> {
    value
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(|value| value.as_u64().map(|seat| seat as Seat))
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn seat_i64_map(value: Option<&Value>) -> BTreeMap<Seat, i64> {
    value
        .and_then(Value::as_object)
        .map(|object| {
            object
                .iter()
                .filter_map(|(seat, value)| seat.parse::<Seat>().ok().zip(value.as_i64()))
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn deserialize_seat_i64_map<'de, D>(
    deserializer: D,
) -> Result<BTreeMap<Seat, i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(seat_i64_map(value.as_ref()))
}

pub(crate) fn null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}
