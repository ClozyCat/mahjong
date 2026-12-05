use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::core::error::EngineError;
use crate::core::ids::{Seat, TileKey};
use crate::core::tile::Tile;

use super::pending::{LastActionContext, PendingAction};
use super::settlement::RoundSettlement;
use super::{PlayerRoundState, WallState, array, bool_or, seat_vec, string_opt, usize_or};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct RoundState {
    pub round_id: String,
    pub dealer_seat: Seat,
    pub round_wind: String,
    pub current_actor: Seat,
    pub phase: String,
    pub wall: WallState,
    pub players: Vec<PlayerRoundState>,
    pub discard_history: Vec<DiscardEventState>,
    pub last_discard: Option<Tile>,
    pub pending_action: Option<PendingAction>,
    pub settlement: Option<RoundSettlement>,
    pub version: u64,
    #[serde(default, deserialize_with = "super::null_default")]
    pub score_trackers: RoundScoreTrackers,
    pub last_action_context: LastActionContext,
    #[serde(flatten)]
    pub rule_state: RuleRuntimeState,
    pub restricted_discard_tile_key: Option<TileKey>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct DiscardEventState {
    pub seat_index: Seat,
    pub tile_key: TileKey,
}

impl RoundState {
    pub(crate) fn from_value(value: &Value) -> Result<Self, EngineError> {
        serde_json::from_value(value.clone()).map_err(Into::into)
    }

    pub(crate) fn to_value(&self) -> Result<Value, serde_json::Error> {
        serde_json::to_value(self)
    }
}

pub const TABLE_EVENT_HAND_CUT: u8 = 1;
pub const TABLE_EVENT_TSUMOGIRI: u8 = 2;
pub const TABLE_EVENT_CHOW: u8 = 3;
pub const TABLE_EVENT_PUNG: u8 = 4;
pub const TABLE_EVENT_EXPOSED_KONG: u8 = 5;
pub const TABLE_EVENT_ADD_KONG: u8 = 6;
pub const TABLE_EVENT_CONCEALED_KONG: u8 = 7;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct TableEventState {
    pub seat_index: Seat,
    pub tile_key: TileKey,
    pub event_kind: u8,
}

impl TableEventState {
    fn from_value(value: &Value) -> Self {
        Self {
            seat_index: value
                .get("seat_index")
                .and_then(Value::as_u64)
                .map(|v| v as Seat)
                .unwrap_or(0),
            tile_key: value
                .get("tile_key")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            event_kind: value
                .get("event_kind")
                .and_then(Value::as_u64)
                .map(|v| v as u8)
                .unwrap_or(TABLE_EVENT_HAND_CUT),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct RoundScoreTrackers {
    pub kong_entries: Vec<KongTrackerEntry>,
    #[serde(default)]
    pub table_events: Vec<TableEventState>,
    #[serde(default)]
    pub discard_is_tsumogiri_by_seat: Vec<Vec<bool>>,
}

impl RoundScoreTrackers {
    pub fn record_discard_tsumogiri(
        &mut self,
        seat_index: usize,
        total_discards_after_push: usize,
        is_tsumogiri: bool,
    ) {
        if self.discard_is_tsumogiri_by_seat.len() <= seat_index {
            self.discard_is_tsumogiri_by_seat
                .resize_with(seat_index + 1, Vec::new);
        }
        let flags = &mut self.discard_is_tsumogiri_by_seat[seat_index];
        let expected_before = total_discards_after_push.saturating_sub(1);
        if flags.len() < expected_before {
            flags.resize(expected_before, false);
        } else if flags.len() > expected_before {
            flags.truncate(expected_before);
        }
        flags.push(is_tsumogiri);
    }

    pub fn pop_claimed_discard_tsumogiri(&mut self, seat_index: usize, remaining_discards: usize) {
        if let Some(flags) = self.discard_is_tsumogiri_by_seat.get_mut(seat_index) {
            flags.truncate(remaining_discards);
        }
    }

    pub fn discard_is_tsumogiri_for_seat(
        &self,
        seat_index: usize,
        discard_count: usize,
    ) -> Vec<bool> {
        let mut out = self
            .discard_is_tsumogiri_by_seat
            .get(seat_index)
            .cloned()
            .unwrap_or_default();
        if out.len() < discard_count {
            out.resize(discard_count, false);
        } else if out.len() > discard_count {
            out.truncate(discard_count);
        }
        out
    }

    pub(crate) fn from_value(value: Option<&Value>) -> Self {
        let Some(value) = value else {
            return Self::default();
        };
        let kong_entries = value
            .get("kong_entries")
            .and_then(Value::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .map(KongTrackerEntry::from_value)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let table_events = value
            .get("table_events")
            .and_then(Value::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .map(TableEventState::from_value)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let discard_is_tsumogiri_by_seat = value
            .get("discard_is_tsumogiri_by_seat")
            .and_then(Value::as_array)
            .map(|seats| {
                seats
                    .iter()
                    .map(|flags| {
                        flags
                            .as_array()
                            .map(|items| {
                                items
                                    .iter()
                                    .map(|v| v.as_bool().unwrap_or(false))
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default()
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        Self {
            kong_entries,
            table_events,
            discard_is_tsumogiri_by_seat,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct KongTrackerEntry {
    pub kong_type: String,
    pub actor_seat: Seat,
    pub payer_seats: Vec<Seat>,
    pub tile_key: Option<TileKey>,
}

impl KongTrackerEntry {
    fn from_value(value: &Value) -> Self {
        Self {
            kong_type: value
                .get("kong_type")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            actor_seat: value
                .get("actor_seat")
                .and_then(Value::as_u64)
                .map(|value| value as Seat)
                .unwrap_or(0),
            payer_seats: seat_vec(value.get("payer_seats")),
            tile_key: string_opt(value, "tile_key"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct RuleRuntimeState {
    #[serde(default, deserialize_with = "super::deserialize_seat_i64_map")]
    pub player_multipliers: BTreeMap<Seat, i64>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::RoundState;
    use crate::core::state::{PendingAction, RoundState as _};

    #[test]
    fn parses_player_multiplier_maps_with_json_object_seat_keys() {
        let round = RoundState::from_value(&json!({
            "round_id": "round-1",
            "dealer_seat": 0,
            "round_wind": "east",
            "current_actor": 0,
            "phase": "playing",
            "player_multipliers": {
                "0": 3,
                "1": 2
            },
            "pending_action": {
                "type": "player_multiplier_selection",
                "responded_seats": [0],
                "selected_multipliers": {
                    "0": 3
                }
            }
        }))
        .expect("round state should parse string-keyed multiplier maps");

        assert_eq!(round.rule_state.player_multipliers.get(&0), Some(&3));
        assert_eq!(round.rule_state.player_multipliers.get(&1), Some(&2));

        let Some(PendingAction::PlayerMultiplierSelection(selection)) = round.pending_action else {
            panic!("expected player multiplier selection pending action");
        };
        assert_eq!(selection.selected_multipliers.get(&0), Some(&3));
    }
}
