//! JSON line protocol for external strategies.

#![allow(missing_docs)]

use rust_decimal::Decimal;

use serde::{Deserialize, Serialize};

use std::collections::HashMap;

use crate::events::{Event, FillRecord, OrderIntent, RejectionRecord};

use crate::events::{ClientOrderId, OpenOrder, OrderId, StrategyId, TimeInForce};
use crate::instrument::InstrumentId;
use crate::strategy::StrategyControl;

/// Wire protocol version advertised in [`InitMsg`], echoed back in [`ReadyMsg`], and required
/// by SDK conformance. v3 evolves additively: new OPTIONAL fields may appear without a bump,
/// while removals, renames, or semantic changes require a new version.
pub const PROTOCOL_VERSION: u32 = 3;

#[derive(Clone, Debug, Serialize, Deserialize)]

pub struct InitMsg {
    pub msg: String,

    pub protocol_version: u32,

    pub instruments: Vec<InstrumentInfo>,

    pub balances: HashMap<String, String>,

    pub config: HashMap<String, String>,

    pub parameters: HashMap<String, serde_json::Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]

pub struct InstrumentInfo {
    pub exchange: String,

    pub symbol: String,

    pub base: String,

    pub quote: String,

    pub asset_class: String,

    pub lot_size: Option<String>,

    pub tick_size: Option<String>,

    pub contract_multiplier: Option<String>,

    pub expiry: Option<String>,

    pub margin_initial_rate: Option<String>,

    pub option_kind: Option<String>,

    pub option_exercise_style: Option<String>,

    pub option_strike: Option<String>,

    pub option_underlying: Option<InstrumentId>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]

pub struct ReadyMsg {
    pub msg: String,

    /// Protocol version the strategy speaks; v2 SDKs never sent this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<u32>,

    #[serde(default)]
    pub capabilities: Vec<String>,
}

/// Refuse a strategy whose `ready` does not speak [`PROTOCOL_VERSION`].
///
/// A `ready` without `protocol_version` can only be a v2 SDK (the field is mandatory from v3
/// on), so the error names protocol 2 in that case.
pub fn require_protocol_version(ready: &ReadyMsg) -> crate::Result<()> {
    let spoken = ready.protocol_version.unwrap_or(2);
    if spoken != PROTOCOL_VERSION {
        return Err(crate::events::Error::StrategyProtocol(format!(
            "strategy speaks protocol {spoken}; engine requires {PROTOCOL_VERSION} — \
             update trading/_sdk"
        )));
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize)]

pub struct StrategySnapshot {
    pub position_qty: String,

    pub mid: Option<String>,

    pub equity: String,

    pub balances: HashMap<String, String>,

    pub instruments: Vec<InstrumentSnapshot>,

    pub pending_orders: Vec<OpenOrder>,

    pub fills: Vec<FillRecord>,

    pub rejections: Vec<RejectionRecord>,

    /// v3 reserved account fields, emitted only while the short-selling policy is active
    /// (documented additive activation in `trading/protocol.md`; no version bump).
    /// Borrowed share quantity on the primary instrument.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub borrowed_qty: Option<String>,

    /// Short-sale proceeds held as collateral across all rows (reduce buying power only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restricted_proceeds: Option<String>,

    /// `quote_free - restricted_proceeds - margin_required` in the primary quote currency.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub free_collateral: Option<String>,

    /// Initial margin reserved by open borrows (`initial_pct x borrowed x mid`, summed).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub margin_required: Option<String>,

    /// v3 reserved field, ACTIVE while `[analytics]` is enabled and its sourced inputs
    /// resolve at the event instant (documented additive activation in
    /// `trading/protocol.md`; no version bump). Per-option theoretical value and greeks
    /// as JSON numbers (f64) — reporting/strategy inputs only, never an execution input.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub analytics_greeks: Option<Vec<crate::metrics::OptionAnalyticsRow>>,
}

#[derive(Clone, Debug, Serialize)]
pub struct InstrumentSnapshot {
    pub instrument: InstrumentId,

    pub position_qty: String,

    pub mid: Option<String>,
}

#[derive(Clone, Debug, Serialize)]

pub struct EventMsg {
    pub msg: String,

    pub seq: u64,

    pub event: Event,

    pub ctx: StrategySnapshot,
}

#[derive(Clone, Debug, Serialize, Deserialize)]

pub struct IntentJson {
    pub instrument: InstrumentId,

    pub side: crate::events::Side,

    pub order_type: crate::events::OrderType,

    pub qty: String,

    pub price: Option<String>,

    #[serde(default)]
    pub stop_price: Option<String>,

    #[serde(default)]
    pub strategy_id: Option<String>,

    #[serde(default)]
    pub client_order_id: Option<String>,

    #[serde(default)]
    pub oco_group: Option<String>,

    /// `"gtc"` (default), `"day"`, `"ioc"`, or `"fok"`.
    #[serde(default)]
    pub time_in_force: TimeInForce,

    #[serde(default)]
    pub reduce_only: bool,

    /// Multi-leg structure id shared by sibling legs (ACTIVE; formerly reserved). Stamped
    /// on fills for attribution and consumed by the configured `multi_leg` policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_group: Option<String>,

    /// Optional net-debit cap for the leg group under `all_or_none_net_debit` (quote
    /// units at current marks; the smallest cap across a group's legs applies).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_limit: Option<String>,
}

/// `cancel` intent: target exactly one of the engine order id or the client order id.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CancelJson {
    #[serde(default = "kind_cancel")]
    pub kind: String,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order_id: Option<OrderId>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_order_id: Option<String>,
}

/// `replace` intent: cancel the target and place a successor carrying the overridden fields.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReplaceJson {
    #[serde(default = "kind_replace")]
    pub kind: String,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_order_id: Option<OrderId>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_client_order_id: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qty: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_price: Option<String>,
}

/// `exercise` intent: exercise `qty` contracts of a long American option immediately.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExerciseJson {
    #[serde(default = "kind_exercise")]
    pub kind: String,

    pub instrument: InstrumentId,

    pub qty: String,
}

fn kind_cancel() -> String {
    "cancel".into()
}

fn kind_replace() -> String {
    "replace".into()
}

fn kind_exercise() -> String {
    "exercise".into()
}

/// One element of [`IntentsMsg::intents`]: an order placement (no `kind` field or
/// `"kind": "order"`), a targeted cancel, a cancel/replace, or an American early exercise.
#[derive(Clone, Debug, Serialize)]
#[serde(untagged)]
pub enum ActionJson {
    Order(IntentJson),
    Cancel(CancelJson),
    Replace(ReplaceJson),
    Exercise(ExerciseJson),
}

impl<'de> Deserialize<'de> for ActionJson {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error as _;
        let value = serde_json::Value::deserialize(deserializer)?;
        let kind = value.get("kind").and_then(serde_json::Value::as_str);
        match kind {
            None | Some("order") => serde_json::from_value(value)
                .map(ActionJson::Order)
                .map_err(D::Error::custom),
            Some("cancel") => serde_json::from_value(value)
                .map(ActionJson::Cancel)
                .map_err(D::Error::custom),
            Some("replace") => serde_json::from_value(value)
                .map(ActionJson::Replace)
                .map_err(D::Error::custom),
            Some("exercise") => serde_json::from_value(value)
                .map(ActionJson::Exercise)
                .map_err(D::Error::custom),
            Some(other) => Err(D::Error::custom(format!(
                "unknown intent kind `{other}` (expected order, cancel, replace, or exercise)"
            ))),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]

pub struct IntentsMsg {
    pub msg: String,

    pub seq: u64,

    pub intents: Vec<ActionJson>,

    #[serde(default)]
    pub cancel_order_ids: Vec<OrderId>,

    #[serde(default)]
    pub cancel_client_order_ids: Vec<String>,

    #[serde(default)]
    pub cancel_all: bool,

    #[serde(default)]
    pub flatten: bool,

    #[serde(default)]
    pub diagnostics: serde_json::Map<String, serde_json::Value>,
}

#[derive(Clone, Debug, Serialize)]
pub struct FinishMsg {
    pub msg: String,

    pub seq: u64,

    pub ctx: StrategySnapshot,
}

#[derive(Clone, Debug, Serialize, Deserialize)]

pub struct ShutdownMsg {
    pub msg: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]

pub struct ErrorMsg {
    pub msg: String,

    pub detail: String,
}

pub fn snapshot_from(
    state: &crate::state::GlobalState,

    instrument: &InstrumentId,

    fills_from: usize,

    rejections_from: usize,
) -> StrategySnapshot {
    let mut balances = HashMap::new();

    for (a, v) in &state.balances {
        balances.insert(a.0.to_string(), v.to_string());
    }

    let short = short_account_fields(state, instrument);

    StrategySnapshot {
        position_qty: state.position_qty(instrument).to_string(),

        mid: state.mid_or_last(instrument).map(|d| d.to_string()),

        equity: state
            .mark_to_market_equity(instrument)
            .unwrap_or(Decimal::ZERO)
            .to_string(),

        balances,

        instruments: state
            .registry
            .iter()
            .map(|(index, instrument, _)| InstrumentSnapshot {
                instrument: instrument.clone(),
                position_qty: state.positions[index.0].to_string(),
                mid: state.mid_or_last_ix(index.0).map(|value| value.to_string()),
            })
            .collect(),

        pending_orders: state.open_orders.working_orders(),

        fills: state.fill_log[fills_from.min(state.fill_log.len())..].to_vec(),

        rejections: state.rejection_log[rejections_from.min(state.rejection_log.len())..].to_vec(),

        borrowed_qty: short.as_ref().map(|fields| fields.borrowed_qty.clone()),

        restricted_proceeds: short
            .as_ref()
            .map(|fields| fields.restricted_proceeds.clone()),

        free_collateral: short
            .as_ref()
            .and_then(|fields| fields.free_collateral.clone()),

        margin_required: short.as_ref().map(|fields| fields.margin_required.clone()),

        analytics_greeks: None,
    }
}

/// Rendered short-selling account fields for one snapshot (see [`ShortAccountFields`]).
struct ShortAccountFields {
    borrowed_qty: String,
    restricted_proceeds: String,
    free_collateral: Option<String>,
    margin_required: String,
}

/// Reserved v3 account fields, activated with the short-selling policy: `borrowed_qty` is
/// the primary instrument's row; the collateral figures are account-level in the primary
/// quote currency (`free_collateral = quote_free - restricted_proceeds - margin_required`).
fn short_account_fields(
    state: &crate::state::GlobalState,
    instrument: &InstrumentId,
) -> Option<ShortAccountFields> {
    if !state.short.is_active() {
        return None;
    }
    let ix = state.registry.index_of(instrument).map(|index| index.0);
    let quote = state
        .registry
        .meta_by_id(instrument)
        .map(|meta| &meta.quote);
    let margin_required = state.short_margin_reserved(state.short.initial_pct(), None);
    let free_collateral = quote.map(|quote| {
        state.balances.get(quote).copied().unwrap_or(Decimal::ZERO)
            - state.short.restricted_total()
            - margin_required
    });
    Some(ShortAccountFields {
        borrowed_qty: ix
            .map_or(Decimal::ZERO, |ix| state.short.borrowed_qty(ix))
            .to_string(),
        restricted_proceeds: state.short.restricted_total().to_string(),
        free_collateral: free_collateral.map(|value| value.to_string()),
        margin_required: margin_required.to_string(),
    })
}

pub fn intents_to_orders(intents: Vec<IntentJson>) -> crate::Result<Vec<OrderIntent>> {
    intents.into_iter().map(intent_to_order).collect()
}

/// Order placements plus targeted cancel/replace controls decoded from one `intents` reply.
#[derive(Debug, Default)]
pub struct StrategyActions {
    pub orders: Vec<OrderIntent>,

    pub controls: Vec<StrategyControl>,
}

/// Map the `intents` array onto engine commands.
///
/// `cancel` becomes [`StrategyControl::CancelOrder`] / [`StrategyControl::CancelClientOrder`]
/// (the same paths as the top-level `cancel_order_ids` / `cancel_client_order_ids` fields);
/// `replace` resolves its target against the working orders in `state` and becomes
/// [`StrategyControl::ReplaceOrder`] with a successor intent inheriting every unoverridden
/// field from the target; `exercise` becomes [`StrategyControl::Exercise`] (long American
/// options only — the engine validates style, position, and expiry when applying it).
/// The reserved `leg_group` order field is still rejected here.
pub fn actions_to_commands(
    state: &crate::state::GlobalState,
    actions: Vec<ActionJson>,
) -> crate::Result<StrategyActions> {
    let mut out = StrategyActions::default();
    for action in actions {
        match action {
            ActionJson::Order(intent) => out.orders.push(intent_to_order(intent)?),
            ActionJson::Cancel(cancel) => out.controls.push(cancel_to_control(cancel)?),
            ActionJson::Replace(replace) => out.controls.push(replace_to_control(state, replace)?),
            ActionJson::Exercise(exercise) => {
                out.controls.push(exercise_to_control(exercise)?);
            }
        }
    }
    Ok(out)
}

fn exercise_to_control(exercise: ExerciseJson) -> crate::Result<StrategyControl> {
    let qty: Decimal = exercise
        .qty
        .parse()
        .map_err(|_| crate::events::Error::Invalid(format!("bad exercise qty {}", exercise.qty)))?;
    if qty <= Decimal::ZERO {
        return Err(crate::events::Error::Invalid(
            "exercise qty must be positive".into(),
        ));
    }
    Ok(StrategyControl::Exercise(exercise.instrument, qty))
}

fn cancel_to_control(cancel: CancelJson) -> crate::Result<StrategyControl> {
    match (cancel.order_id, cancel.client_order_id) {
        (Some(order_id), None) => Ok(StrategyControl::CancelOrder(order_id)),
        (None, Some(client_id)) => Ok(StrategyControl::CancelClientOrder(ClientOrderId(client_id))),
        _ => Err(crate::events::Error::Invalid(
            "cancel requires exactly one of order_id or client_order_id".into(),
        )),
    }
}

fn replace_to_control(
    state: &crate::state::GlobalState,
    replace: ReplaceJson,
) -> crate::Result<StrategyControl> {
    let target = resolve_replace_target(
        state,
        replace.target_order_id,
        replace.target_client_order_id,
    )?;
    let qty = match replace.qty {
        Some(raw) => {
            let qty: Decimal = raw
                .parse()
                .map_err(|_| crate::events::Error::Invalid(format!("bad replace qty {raw}")))?;
            if qty <= Decimal::ZERO {
                return Err(crate::events::Error::Invalid(
                    "replace qty must be positive".into(),
                ));
            }
            qty
        }
        None => target.remaining_qty,
    };
    let intent = OrderIntent {
        instrument: target.instrument.clone(),
        side: target.side,
        order_type: target.order_type,
        price: parse_optional_decimal(replace.price.as_deref(), "replace price")?.or(target.price),
        stop_price: parse_optional_decimal(replace.stop_price.as_deref(), "replace stop_price")?
            .or(target.stop_price),
        qty,
        client_order_id: target.client_order_id.clone(),
        oco_group: target.oco_group.clone(),
        source: crate::events::OrderIntentSource::User,
        time_in_force: target.time_in_force,
        reduce_only: target.reduce_only,
        strategy_id: target.strategy_id.clone(),
        leg_group: target.leg_group.clone(),
        net_limit: None,
    };
    Ok(StrategyControl::ReplaceOrder(target.id, intent))
}

fn resolve_replace_target(
    state: &crate::state::GlobalState,
    order_id: Option<OrderId>,
    client_order_id: Option<String>,
) -> crate::Result<OpenOrder> {
    match (order_id, client_order_id) {
        (Some(id), None) => state.open_orders.get(&id).cloned().ok_or_else(|| {
            crate::events::Error::Invalid(format!("replace targets unknown order id {}", id.0))
        }),
        (None, Some(client_id)) => {
            let mut matches = state
                .open_orders
                .values()
                .filter(|order| {
                    order.client_order_id.as_ref().map(|c| c.0.as_str()) == Some(client_id.as_str())
                })
                .cloned();
            let target = matches.next().ok_or_else(|| {
                crate::events::Error::Invalid(format!(
                    "replace targets unknown client order id {client_id}"
                ))
            })?;
            if matches.next().is_some() {
                return Err(crate::events::Error::Invalid(format!(
                    "replace target client order id {client_id} matches multiple working orders"
                )));
            }
            Ok(target)
        }
        _ => Err(crate::events::Error::Invalid(
            "replace requires exactly one of target_order_id or target_client_order_id".into(),
        )),
    }
}

fn intent_to_order(intent: IntentJson) -> crate::Result<OrderIntent> {
    let qty: Decimal = intent
        .qty
        .parse()
        .map_err(|_| crate::events::Error::Invalid(format!("bad qty {}", intent.qty)))?;

    if qty <= Decimal::ZERO {
        return Err(crate::events::Error::Invalid("qty must be positive".into()));
    }

    let price = parse_optional_decimal(intent.price.as_deref(), "price")?;
    let stop_price = parse_optional_decimal(intent.stop_price.as_deref(), "stop_price")?;
    let net_limit = parse_optional_decimal(intent.net_limit.as_deref(), "net_limit")?;
    if net_limit.is_some() && intent.leg_group.is_none() {
        return Err(crate::events::Error::Invalid(
            "net_limit requires a leg_group".into(),
        ));
    }

    Ok(OrderIntent {
        instrument: intent.instrument,
        side: intent.side,
        order_type: intent.order_type,
        price,
        stop_price,
        qty,
        client_order_id: intent.client_order_id.map(ClientOrderId),
        oco_group: intent.oco_group,
        source: crate::events::OrderIntentSource::User,
        time_in_force: intent.time_in_force,
        reduce_only: intent.reduce_only,
        strategy_id: intent.strategy_id.map(StrategyId::new),
        leg_group: intent.leg_group,
        net_limit,
    })
}

fn parse_optional_decimal(value: Option<&str>, name: &str) -> crate::Result<Option<Decimal>> {
    value
        .map(|raw| {
            raw.parse()
                .map_err(|_| crate::events::Error::Invalid(format!("bad {name} {raw}")))
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::events::{OrderStatus, Side};
    use crate::instrument::Asset;
    use crate::state::{GlobalState, InstrumentRegistry};

    fn sample_intent() -> IntentJson {
        IntentJson {
            instrument: InstrumentId::new("test", "BTCUSDT"),

            side: Side::Buy,

            order_type: crate::events::OrderType::StopMarket,

            qty: "1".into(),

            price: None,

            stop_price: Some("50000".into()),

            strategy_id: Some("sleeve_a".into()),

            client_order_id: Some("cid-1".into()),

            oco_group: Some("entry-bracket".into()),

            time_in_force: TimeInForce::Gtc,

            reduce_only: false,

            leg_group: None,

            net_limit: None,
        }
    }

    fn state_with_resting_limit() -> (GlobalState, OrderId) {
        let instrument = InstrumentId::new("test", "BTCUSDT");
        let mut instruments = std::collections::HashMap::new();
        instruments.insert(
            instrument.clone(),
            crate::state::InstrumentMeta::spot(Asset("BTC".into()), Asset("USDT".into())),
        );
        let balances =
            std::collections::HashMap::from([(Asset("USDT".into()), Decimal::from(10_000u64))]);
        let mut state =
            GlobalState::new(InstrumentRegistry::from_instruments(instruments), balances);
        let order_id = OrderId::from_venue_u64(1);
        state.open_orders.apply_order_update(OpenOrder {
            id: order_id.clone(),
            instrument,
            side: Side::Buy,
            order_type: crate::events::OrderType::Limit,
            price: Some(Decimal::from(30_000u64)),
            stop_price: None,
            remaining_qty: Decimal::from(2u64),
            original_qty: Decimal::from(3u64),
            status: OrderStatus::PartiallyFilled,
            client_order_id: Some(ClientOrderId("resting-1".into())),
            oco_group: None,
            strategy_id: None,
            time_in_force: TimeInForce::Day,
            reduce_only: true,
            replaces: None,
            placed_at: time::OffsetDateTime::UNIX_EPOCH,
            leg_group: None,
        });
        (state, order_id)
    }

    #[test]

    fn ready_roundtrip() {
        let j = serde_json::to_string(&ReadyMsg {
            msg: "ready".into(),
            protocol_version: Some(PROTOCOL_VERSION),
            capabilities: Vec::new(),
        })
        .unwrap();

        let _: ReadyMsg = serde_json::from_str(&j).unwrap();
        assert_eq!(PROTOCOL_VERSION, 3);
    }

    #[test]
    fn version_enforcement_names_both_versions() {
        let ok = ReadyMsg {
            msg: "ready".into(),
            protocol_version: Some(PROTOCOL_VERSION),
            capabilities: Vec::new(),
        };
        assert!(require_protocol_version(&ok).is_ok());

        let missing = ReadyMsg {
            msg: "ready".into(),
            protocol_version: None,
            capabilities: Vec::new(),
        };
        let error = require_protocol_version(&missing).unwrap_err().to_string();
        assert!(error.contains("protocol 2"), "{error}");
        assert!(error.contains("requires 3"), "{error}");
        assert!(error.contains("trading/_sdk"), "{error}");
    }

    #[test]

    fn intent_parses_stop_and_strategy_id() {
        let orders = intents_to_orders(vec![sample_intent()]).unwrap();

        assert_eq!(orders[0].stop_price, Some(Decimal::from(50_000u64)));

        assert_eq!(
            orders[0].strategy_id.as_ref().map(|s| s.0.as_str()),
            Some("sleeve_a")
        );

        assert_eq!(
            orders[0].client_order_id.as_ref().map(|c| c.0.as_str()),
            Some("cid-1")
        );

        assert_eq!(orders[0].oco_group.as_deref(), Some("entry-bracket"));
    }

    #[test]
    fn intent_defaults_and_new_fields_parse() {
        let minimal: ActionJson = serde_json::from_str(
            r#"{"instrument":{"exchange":"test","symbol":"BTCUSDT"},"side":"Buy","order_type":"Market","qty":"1"}"#,
        )
        .unwrap();
        let ActionJson::Order(minimal) = minimal else {
            panic!("expected order action");
        };
        assert_eq!(minimal.time_in_force, TimeInForce::Gtc);
        assert!(!minimal.reduce_only);

        let tagged: ActionJson = serde_json::from_str(
            r#"{"kind":"order","instrument":{"exchange":"test","symbol":"BTCUSDT"},"side":"Sell","order_type":"Limit","qty":"1","price":"9","time_in_force":"ioc","reduce_only":true}"#,
        )
        .unwrap();
        let ActionJson::Order(tagged) = tagged else {
            panic!("expected order action");
        };
        let orders = intents_to_orders(vec![tagged]).unwrap();
        assert_eq!(orders[0].time_in_force, TimeInForce::Ioc);
        assert!(orders[0].reduce_only);
    }

    #[test]
    fn activated_leg_group_and_exercise_map_through() {
        // leg_group is ACTIVE (formerly reserved): it parses onto the order intent.
        let mut intent = sample_intent();
        intent.leg_group = Some("condor-1".into());
        intent.net_limit = Some("125".into());
        let orders = intents_to_orders(vec![intent]).unwrap();
        assert_eq!(orders[0].leg_group.as_deref(), Some("condor-1"));
        assert_eq!(orders[0].net_limit, Some(Decimal::from(125u64)));

        // A net_limit without a leg_group is dead configuration and fails closed.
        let mut dangling = sample_intent();
        dangling.net_limit = Some("125".into());
        let error = intents_to_orders(vec![dangling]).unwrap_err().to_string();
        assert!(error.contains("net_limit requires a leg_group"), "{error}");

        let (state, _) = state_with_resting_limit();
        let exercise: ActionJson = serde_json::from_str(
            r#"{"kind":"exercise","instrument":{"exchange":"test","symbol":"BTCUSDT"},"qty":"2"}"#,
        )
        .unwrap();
        let actions = actions_to_commands(&state, vec![exercise]).unwrap();
        assert!(matches!(
            &actions.controls[0],
            StrategyControl::Exercise(instrument, qty)
                if *instrument == InstrumentId::new("test", "BTCUSDT") && *qty == Decimal::from(2u64)
        ));

        let bad_qty: ActionJson = serde_json::from_str(
            r#"{"kind":"exercise","instrument":{"exchange":"test","symbol":"BTCUSDT"},"qty":"0"}"#,
        )
        .unwrap();
        let error = actions_to_commands(&state, vec![bad_qty])
            .unwrap_err()
            .to_string();
        assert!(error.contains("exercise qty must be positive"), "{error}");
    }

    #[test]
    fn cancel_action_maps_to_cancel_controls() {
        let (state, order_id) = state_with_resting_limit();
        let by_engine_id: ActionJson = serde_json::from_str(&format!(
            r#"{{"kind":"cancel","order_id":"{}"}}"#,
            order_id.0
        ))
        .unwrap();
        let by_client_id: ActionJson =
            serde_json::from_str(r#"{"kind":"cancel","client_order_id":"resting-1"}"#).unwrap();

        let actions = actions_to_commands(&state, vec![by_engine_id, by_client_id]).unwrap();
        assert!(actions.orders.is_empty());
        assert!(matches!(
            &actions.controls[0],
            StrategyControl::CancelOrder(id) if *id == order_id
        ));
        assert!(matches!(
            &actions.controls[1],
            StrategyControl::CancelClientOrder(id) if id.0 == "resting-1"
        ));

        let ambiguous: ActionJson = serde_json::from_str(r#"{"kind":"cancel"}"#).unwrap();
        let error = actions_to_commands(&state, vec![ambiguous])
            .unwrap_err()
            .to_string();
        assert!(error.contains("exactly one of order_id"), "{error}");
    }

    #[test]
    fn replace_action_inherits_target_and_applies_overrides() {
        let (state, order_id) = state_with_resting_limit();
        let replace: ActionJson = serde_json::from_str(
            r#"{"kind":"replace","target_client_order_id":"resting-1","price":"31000"}"#,
        )
        .unwrap();

        let actions = actions_to_commands(&state, vec![replace]).unwrap();
        let StrategyControl::ReplaceOrder(target, intent) = &actions.controls[0] else {
            panic!("expected ReplaceOrder control");
        };
        assert_eq!(*target, order_id);
        assert_eq!(intent.price, Some(Decimal::from(31_000u64)));
        // Unoverridden fields carry over from the working order (qty = remaining).
        assert_eq!(intent.qty, Decimal::from(2u64));
        assert_eq!(intent.side, Side::Buy);
        assert_eq!(intent.time_in_force, TimeInForce::Day);
        assert!(intent.reduce_only);
        assert_eq!(
            intent.client_order_id.as_ref().map(|c| c.0.as_str()),
            Some("resting-1")
        );

        let unknown: ActionJson = serde_json::from_str(
            r#"{"kind":"replace","target_client_order_id":"missing","qty":"1"}"#,
        )
        .unwrap();
        let error = actions_to_commands(&state, vec![unknown])
            .unwrap_err()
            .to_string();
        assert!(error.contains("unknown client order id"), "{error}");
    }
}
