//! Context number providers (`ContextIntProvider` / `ContextFloatProvider`)
//! and the loot conditions that read level facts (weather, world clocks,
//! scoreboard scores, environment attributes), shared by both loot engines
//! (`super::Context::condition` and the items engine's `LootContext::condition`)
//! through the [`ProviderHost`] trait each engine answers.
//!
//! The evaluator mirrors vanilla's `getIntUnsafe`/`getFloatUnsafe`, including
//! which failures throw: arithmetic overflow, division by zero and the like
//! are `ArithmeticException`s ([`Fail::Threw`]), while an unknown type, a
//! missing field, an unregistered provider id, a wrong-kind environment
//! attribute or an empty weighted list throw other exceptions or fail the
//! codec ([`Fail::Failed`]). The public entries are the *safe* reads vanilla's
//! range predicates use (`IntRangePredicate.test(ctx, provider)` calls
//! `getInt`, which catches `ArithmeticException` and reads 0; `getFloat`
//! also reads 0 for a non-finite result): a thrown provider reads 0/0.0, a
//! failed one fails the condition (the Horizon analogue of its table never
//! loading). Other paths (the engines' `int()`/`float()` number reading for
//! functions) keep their existing lenient behaviour and do not use this
//! evaluator's safe reads.
//!
//! Facts of the level come from the roll's captured [`LootPlace`] (see
//! [`super::with_native_loot_place`]): with no captured place the weather,
//! clock, scoreboard, environment and storage facts are uncaptured and those
//! checks fail, except that a `score`/`storage` provider then reads its
//! `fallback` (constant 0 when the field is absent, as vanilla's
//! `optionalFieldOf` defaults it), as it does for a missing score or value.
use super::{LootPlace, int_bounds, level_value_checked, next_int};
use crate::environment_attributes::Value as EnvValue;
use horizon_core::nbt::Tag;
use horizon_core::random::RandomSource;
use serde_json::Value;
use std::collections::HashMap;

/// Recursion guard for nested providers, as the compute evaluator's.
const MAX_DEPTH: u32 = 64;
/// Work budget for one top-level provider read: provider nodes evaluated,
/// plus binomial trials. Acyclic references can still expand exponentially
/// (`add` of two references to the previous definition), so depth alone does
/// not bound a roll; exceeding the budget fails the read closed, while reads
/// within it draw exactly as before.
const MAX_WORK: u32 = 8192;

thread_local! {
    /// Provider reads currently active on this thread, nested through a
    /// host's `eval_condition` callback included: a provider whose condition
    /// refers back to itself re-enters here, where the per-read depth has
    /// reset to 0, so the guard must live across the callback.
    static ACTIVE_READS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Work charged to the outermost active read.
    static READ_WORK: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// One active provider read; entering past [`MAX_DEPTH`] nested reads (a
/// recursive provider/condition cycle) refuses the innermost read.
struct ActiveRead;
impl Drop for ActiveRead {
    fn drop(&mut self) {
        ACTIVE_READS.with(|active| active.set(active.get().saturating_sub(1)));
    }
}
fn enter_read() -> Option<ActiveRead> {
    ACTIVE_READS.with(|active| {
        let next = active.get() + 1;
        if next > MAX_DEPTH {
            return None;
        }
        if next == 1 {
            READ_WORK.with(|work| work.set(0));
        }
        active.set(next);
        Some(ActiveRead)
    })
}
/// Charge `n` units of work to the outermost read; true past the budget.
/// Outside any read (direct evaluator calls in tests) nothing is charged.
fn over_work_budget(n: u32) -> bool {
    ACTIVE_READS.with(|active| {
        if active.get() == 0 {
            return false;
        }
        READ_WORK.with(|work| {
            let next = work.get().saturating_add(n);
            work.set(next);
            next > MAX_WORK
        })
    })
}

/// What evaluating a provider reads of the roll it runs in. Each loot engine
/// answers it from its own context: the roll's random, the enchantment level
/// its effect carries, the scoreboard holder of a named entity parameter, the
/// registered providers of its data, and its own condition evaluator (the
/// `conditional` and `number_dispatcher` providers test conditions).
pub trait ProviderHost<R: RandomSource> {
    fn rand(&mut self) -> &mut R;
    /// `LootContextParams.ENCHANTMENT_LEVEL`, 0 where the roll binds none.
    fn enchant_level(&self) -> i32;
    /// The scoreboard holder name (`Entity.getScoreHolder`) of the entity the
    /// `EntityTarget` parameter `target` names, when the roll binds one and
    /// its capture named its holder.
    fn score_holder(&self, target: &str) -> Option<String>;
    /// The engine's `LootItemCondition` evaluation, for a provider's
    /// `condition` field.
    fn eval_condition(&mut self, c: &Value) -> bool;
    /// `Registries.CONTEXT_INT_PROVIDER` by id, as the data loaded it.
    fn int_providers(&self) -> &HashMap<String, Value>;
    /// `Registries.CONTEXT_FLOAT_PROVIDER` by id, as the data loaded it.
    fn float_providers(&self) -> &HashMap<String, Value>;
}

/// How an unsafe provider read failed, mirroring vanilla's throw taxonomy:
/// `Threw` is an `ArithmeticException` (the safe read catches it as 0);
/// `Failed` is anything else (a codec failure, an `IllegalStateException`
/// from a wrong-kind conversion or an empty weighted list, our depth guard),
/// which the safe read does not catch.
enum Fail {
    Threw,
    Failed,
}

/// A provider type name without its namespace, as the name-codec reads it (a
/// bare name is `minecraft:`'s; another namespace's is a mod kind, which this
/// evaluator does not know).
fn provider_type(v: &Value) -> &str {
    let ty = v["type"].as_str().unwrap_or("");
    ty.strip_prefix("minecraft:").unwrap_or(ty)
}

/// A registered provider id with its namespace made explicit, as a holder
/// codec reads a bare string.
fn provider_id(id: &str) -> String {
    if id.contains(':') {
        id.to_owned()
    } else {
        format!("minecraft:{id}")
    }
}

/// `Math.max(float, float)`: propagates NaN, where `f32::max` swallows it
/// for the other operand (vanilla's `Maximum` folds with `Math.max`).
fn java_max(a: f32, b: f32) -> f32 {
    if a.is_nan() || b.is_nan() {
        f32::NAN
    } else {
        a.max(b)
    }
}

/// `Math.min(float, float)`: propagates NaN, as [`java_max`].
fn java_min(a: f32, b: f32) -> f32 {
    if a.is_nan() || b.is_nan() {
        f32::NAN
    } else {
        a.min(b)
    }
}

/// `ContextIntProvider.getInt` of `v` in this roll: the safe read the
/// `int_value_check` range test uses. A provider that throws an
/// `ArithmeticException` reads 0; one that fails otherwise (unknown type,
/// missing field, unregistered id) is `None`, and the condition fails.
pub fn eval_int_provider<R: RandomSource, H: ProviderHost<R>>(
    host: &mut H,
    place: Option<&LootPlace>,
    v: &Value,
) -> Option<i32> {
    let _read = enter_read()?;
    match int_at(host, place, v, 0) {
        Ok(x) => Some(x),
        Err(Fail::Threw) => Some(0),
        Err(Fail::Failed) => None,
    }
}

/// `ContextFloatProvider.getFloat` of `v` in this roll: the safe read the
/// `float_value_check` range test uses. A provider that throws, or yields a
/// non-finite float, reads 0.0; one that fails otherwise is `None`.
pub fn eval_float_provider<R: RandomSource, H: ProviderHost<R>>(
    host: &mut H,
    place: Option<&LootPlace>,
    v: &Value,
) -> Option<f32> {
    let _read = enter_read()?;
    match float_at(host, place, v, 0) {
        Ok(x) if x.is_finite() => Some(x),
        Ok(_) => Some(0.0),
        Err(Fail::Threw) => Some(0.0),
        Err(Fail::Failed) => None,
    }
}

fn int_at<R: RandomSource, H: ProviderHost<R>>(
    host: &mut H,
    place: Option<&LootPlace>,
    v: &Value,
    depth: u32,
) -> Result<i32, Fail> {
    if depth > MAX_DEPTH || over_work_budget(1) {
        return Err(Fail::Failed);
    }
    let d = depth + 1;
    match v {
        Value::Number(n) => {
            Ok(n.as_i64()
                .unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64) as i32)
        }
        Value::String(id) => {
            // Cloned: the recursive call mutably borrows the host.
            let def = host
                .int_providers()
                .get(&provider_id(id))
                .ok_or(Fail::Failed)?
                .clone();
            int_at(host, place, &def, d)
        }
        Value::Object(_) => {
            let field = |host: &mut H, k: &str| match v.get(k) {
                Some(x) => int_at(host, place, x, d),
                None => Err(Fail::Failed),
            };
            let inputs = |host: &mut H| -> Result<Vec<i32>, Fail> {
                let list: Vec<Value> = match v.get("inputs") {
                    Some(Value::Array(a)) => a.clone(),
                    Some(other) => vec![other.clone()],
                    None => Vec::new(),
                };
                list.iter().map(|x| int_at(host, place, x, d)).collect()
            };
            // `ContextIntProvider.longToIntSafe`.
            let safe = |x: i64| i32::try_from(x).map_err(|_| Fail::Threw);
            Ok(match provider_type(v) {
                "constant" => field(host, "value")?,
                "uniform" => {
                    let min = field(host, "min")?;
                    let max = field(host, "max")?;
                    // The inclusive width need not fit `next_int_bound`'s
                    // `i32` bound (e.g. `0..=i32::MAX`); an unrepresentable
                    // width fails the provider instead of overflowing.
                    let width = i64::from(max) - i64::from(min) + 1;
                    if min < max && width > i64::from(i32::MAX) {
                        return Err(Fail::Failed);
                    }
                    next_int(host.rand(), min, max)
                }
                "binomial" => {
                    let n = field(host, "n")?;
                    // `getFloatOrThrow`: a non-finite probability throws.
                    let p = float_at(host, place, v.get("p").ok_or(Fail::Failed)?, d)?;
                    if !p.is_finite() {
                        return Err(Fail::Threw);
                    }
                    // Each trial is work charged to the read's budget, so a
                    // huge `n` fails closed instead of drawing unboundedly;
                    // trials within the budget draw as before.
                    let mut hits = 0i32;
                    for _ in 0..n {
                        if over_work_budget(1) {
                            return Err(Fail::Failed);
                        }
                        if host.rand().next_float() < p {
                            hits += 1;
                        }
                    }
                    hits
                }
                "score" => {
                    let objective = v["score"].as_str().ok_or(Fail::Failed)?;
                    let target = v.get("target").ok_or(Fail::Failed)?;
                    let holder = score_name(host, target);
                    let found = holder.as_deref().and_then(|h| {
                        place
                            .and_then(|p| p.scoreboard.as_deref())
                            .and_then(|b| b.score(h, objective))
                    });
                    match found {
                        Some(score) => score,
                        // Missing holder, objective or score reads the fallback.
                        None => fallback_int(host, place, v, d)?,
                    }
                }
                "storage" => match storage_tag(place, v).and_then(tag_int_value) {
                    Some(n) => n,
                    None => fallback_int(host, place, v, d)?,
                },
                "environment_attribute" => {
                    let id = v["attribute"].as_str().ok_or(Fail::Failed)?;
                    // Only the `integer` attribute type converts to int in
                    // vanilla; every attribute Horizon registers is another
                    // type, whose `toInt` throws (not an ArithmeticException,
                    // so the safe read does not catch it).
                    let _ = (id, place);
                    return Err(Fail::Failed);
                }
                "from_float" => {
                    let f = float_at(host, place, v.get("input").ok_or(Fail::Failed)?, d)?;
                    // `ContextIntProvider.floatToIntSafe`.
                    if !f.is_finite() {
                        return Err(Fail::Threw);
                    }
                    safe(f as i64)?
                }
                "add" => safe(inputs(host)?.iter().map(|&x| i64::from(x)).sum())?,
                "mul" => safe(
                    inputs(host)?
                        .iter()
                        .fold(1i64, |a, &x| a.wrapping_mul(i64::from(x))),
                )?,
                "avg" => {
                    let xs = inputs(host)?;
                    if xs.is_empty() {
                        return Err(Fail::Threw);
                    }
                    let sum: i64 = xs.iter().map(|&x| i64::from(x)).sum();
                    safe(sum / xs.len() as i64)?
                }
                "max" => inputs(host)?.into_iter().fold(i32::MIN, i32::max),
                "min" => inputs(host)?.into_iter().fold(i32::MAX, i32::min),
                "sub" => {
                    let a = field(host, "left")?;
                    let b = field(host, "right")?;
                    a.checked_sub(b).ok_or(Fail::Threw)?
                }
                "div" | "mod" | "floor_div" | "floor_mod" => {
                    let ty = provider_type(v);
                    let a = field(host, "left")?;
                    let b = field(host, "right")?;
                    if b == 0 {
                        return Err(Fail::Threw);
                    }
                    match ty {
                        // Java `idiv`/`irem`: `MIN_VALUE / -1` wraps.
                        "div" => a.wrapping_div(b),
                        "mod" => a.wrapping_rem(b),
                        // `Math.floorMod(x, -1)` is 0; `floorDivExact` throws there.
                        "floor_mod" if b == -1 => 0,
                        "floor_mod" => {
                            a.rem_euclid(b) + if b < 0 && a.rem_euclid(b) != 0 { b } else { 0 }
                        }
                        _ => {
                            if a == i32::MIN && b == -1 {
                                return Err(Fail::Threw);
                            }
                            a.div_euclid(b) - if b < 0 && a.rem_euclid(b) != 0 { 1 } else { 0 }
                        }
                    }
                }
                "pow" => {
                    let base = field(host, "base")?;
                    let exp = field(host, "exponent")?;
                    // `Math.powExact`: 0^0 and a negative exponent throw.
                    if (base == 0 && exp == 0) || exp < 0 {
                        return Err(Fail::Threw);
                    }
                    base.checked_pow(exp as u32).ok_or(Fail::Threw)?
                }
                "abs" => field(host, "input")?.checked_abs().ok_or(Fail::Threw)?,
                "negate" => field(host, "input")?.checked_neg().ok_or(Fail::Threw)?,
                "conditional" => {
                    if host.eval_condition(v.get("condition").ok_or(Fail::Failed)?) {
                        int_at(host, place, v.get("on_true").ok_or(Fail::Failed)?, d)?
                    } else {
                        // `on_false` is optional, defaulting to exactly(0).
                        match v.get("on_false") {
                            Some(branch) => int_at(host, place, branch, d)?,
                            None => 0,
                        }
                    }
                }
                "number_dispatcher" => match dispatcher_branch(host, v) {
                    Some(Some(selected)) => int_at(host, place, selected, d)?,
                    Some(None) => return Err(Fail::Failed),
                    // `default` is optional, defaulting to exactly(0).
                    None => 0,
                },
                "weighted_list" => {
                    let picked = weighted_pick(host, v).ok_or(Fail::Failed)?;
                    int_at(host, place, picked, d)?
                }
                _ => return Err(Fail::Failed),
            })
        }
        _ => Err(Fail::Failed),
    }
}

/// A `score`/`storage` provider's `fallback`, or the codec's default
/// constant 0 when the field is absent (`optionalFieldOf` of `exactly(0)`).
fn fallback_int<R: RandomSource, H: ProviderHost<R>>(
    host: &mut H,
    place: Option<&LootPlace>,
    v: &Value,
    depth: u32,
) -> Result<i32, Fail> {
    match v.get("fallback") {
        Some(f) => int_at(host, place, f, depth),
        None => Ok(0),
    }
}

fn fallback_float<R: RandomSource, H: ProviderHost<R>>(
    host: &mut H,
    place: Option<&LootPlace>,
    v: &Value,
    depth: u32,
) -> Result<f32, Fail> {
    match v.get("fallback") {
        Some(f) => float_at(host, place, f, depth),
        None => Ok(0.0),
    }
}

fn float_at<R: RandomSource, H: ProviderHost<R>>(
    host: &mut H,
    place: Option<&LootPlace>,
    v: &Value,
    depth: u32,
) -> Result<f32, Fail> {
    if depth > MAX_DEPTH || over_work_budget(1) {
        return Err(Fail::Failed);
    }
    let d = depth + 1;
    match v {
        Value::Number(n) => Ok(n.as_f64().unwrap_or(0.0) as f32),
        Value::String(id) => {
            let def = host
                .float_providers()
                .get(&provider_id(id))
                .ok_or(Fail::Failed)?
                .clone();
            float_at(host, place, &def, d)
        }
        Value::Object(_) => {
            let field = |host: &mut H, k: &str| match v.get(k) {
                Some(x) => float_at(host, place, x, d),
                None => Err(Fail::Failed),
            };
            let inputs = |host: &mut H| -> Result<Vec<f32>, Fail> {
                let list: Vec<Value> = match v.get("inputs") {
                    Some(Value::Array(a)) => a.clone(),
                    Some(other) => vec![other.clone()],
                    None => Vec::new(),
                };
                list.iter().map(|x| float_at(host, place, x, d)).collect()
            };
            Ok(match provider_type(v) {
                "constant" => field(host, "value")?,
                "uniform" => {
                    let min = field(host, "min")?;
                    let max = field(host, "max")?;
                    if min >= max {
                        min
                    } else {
                        host.rand().next_float() * (max - min) + min
                    }
                }
                "enchantment_level" => {
                    level_value_checked(&v["amount"], host.enchant_level()).ok_or(Fail::Failed)?
                }
                "environment_attribute" => {
                    let id = v["attribute"].as_str().ok_or(Fail::Failed)?;
                    let sampled = environment_sample(place, id).ok_or(Fail::Failed)?;
                    match sampled {
                        EnvValue::Float(f) => *f,
                        // Only float/angle attribute types convert; the rest throw.
                        _ => return Err(Fail::Failed),
                    }
                }
                "storage" => match storage_tag(place, v).and_then(tag_float_value) {
                    Some(n) => n,
                    None => fallback_float(host, place, v, d)?,
                },
                "from_int" => {
                    let x = int_at(host, place, v.get("input").ok_or(Fail::Failed)?, d)?;
                    x as f32
                }
                "add" => inputs(host)?.iter().fold(0.0f32, |a, &x| a + x),
                "mul" => inputs(host)?.iter().fold(1.0f32, |a, &x| a * x),
                "avg" => {
                    let xs = inputs(host)?;
                    xs.iter().fold(0.0f32, |a, &x| a + x) / xs.len() as f32
                }
                "length" => inputs(host)?.iter().fold(0.0f32, |a, &x| a + x * x).sqrt(),
                "max" => inputs(host)?.into_iter().fold(-f32::MAX, java_max),
                "min" => inputs(host)?.into_iter().fold(f32::MAX, java_min),
                "sub" => {
                    let a = field(host, "left")?;
                    let b = field(host, "right")?;
                    a - b
                }
                "div" => {
                    let a = field(host, "left")?;
                    let b = field(host, "right")?;
                    a / b
                }
                "mod" => {
                    // Vanilla evaluates `right` first and returns NaN for a
                    // zero divisor without evaluating `left`.
                    let b = field(host, "right")?;
                    if b == 0.0 {
                        f32::NAN
                    } else {
                        field(host, "left")? % b
                    }
                }
                "pow" => {
                    let base = field(host, "base")?;
                    let exp = field(host, "exponent")?;
                    if base == 0.0 && exp == 0.0 {
                        f32::NAN
                    } else {
                        f64::from(base).powf(f64::from(exp)) as f32
                    }
                }
                "abs" => field(host, "input")?.abs(),
                "negate" => -field(host, "input")?,
                "floor" => field(host, "input")?.floor(),
                // `Mth.ceil` returns an int.
                "ceil" => field(host, "input")?.ceil() as i32 as f32,
                "round" => horizon_core::jmath::round_f32(field(host, "input")?) as f32,
                "truncate" => field(host, "input")?.trunc(),
                "sqrt" => field(host, "input")?.sqrt(),
                "sin" => horizon_core::geometry::trig::sin(f64::from(field(host, "input")?)),
                "cos" => horizon_core::geometry::trig::cos(f64::from(field(host, "input")?)),
                "conditional" => {
                    if host.eval_condition(v.get("condition").ok_or(Fail::Failed)?) {
                        float_at(host, place, v.get("on_true").ok_or(Fail::Failed)?, d)?
                    } else {
                        // `on_false` is optional, defaulting to exactly(0.0).
                        match v.get("on_false") {
                            Some(branch) => float_at(host, place, branch, d)?,
                            None => 0.0,
                        }
                    }
                }
                "number_dispatcher" => match dispatcher_branch(host, v) {
                    Some(Some(selected)) => float_at(host, place, selected, d)?,
                    Some(None) => return Err(Fail::Failed),
                    // `default` is optional, defaulting to exactly(0.0).
                    None => 0.0,
                },
                "weighted_list" => {
                    let picked = weighted_pick(host, v).ok_or(Fail::Failed)?;
                    float_at(host, place, picked, d)?
                }
                _ => return Err(Fail::Failed),
            })
        }
        _ => Err(Fail::Failed),
    }
}

/// The branch a `number_dispatcher` selects: the first case whose condition
/// holds, else its `default`. Cases test in order, as vanilla's. The outer
/// `Option` is `None` only when no case holds and no `default` is present
/// (the caller then reads the codec's exactly(0) default); a selected case
/// (or `default`) without a `value` is `Some(None)`.
fn dispatcher_branch<'v, R: RandomSource, H: ProviderHost<R>>(
    host: &mut H,
    v: &'v Value,
) -> Option<Option<&'v Value>> {
    for case in v["cases"].as_array().into_iter().flatten() {
        let holds = case
            .get("condition")
            .is_some_and(|c| host.eval_condition(c));
        if holds {
            return Some(case.get("value"));
        }
    }
    v.get("default").map(Some)
}

/// The entry a `weighted_list` distribution draws. `WeightedList.getRandomOrThrow`
/// throws on an empty or all-nonpositive list.
fn weighted_pick<'v, R: RandomSource, H: ProviderHost<R>>(
    host: &mut H,
    v: &'v Value,
) -> Option<&'v Value> {
    // Every weight is validated before summing or drawing: an omitted weight
    // defaults to 1, but a negative, nonnumeric or out-of-`i32` one fails the
    // provider (a positive total alone would mask `-1` beside `2`).
    let entries: Vec<(&Value, i32)> = v["distribution"]
        .as_array()?
        .iter()
        .map(|e| {
            let data = e.get("data")?;
            let weight = match e.get("weight") {
                None => 1,
                Some(w) => i32::try_from(w.as_i64()?).ok()?,
            };
            (weight >= 0).then_some((data, weight))
        })
        .collect::<Option<Vec<_>>>()?;
    let total: i64 = entries.iter().map(|(_, w)| i64::from(*w)).sum();
    if total <= 0 {
        return None;
    }
    let total = i32::try_from(total).ok()?;
    let mut pick = host.rand().next_int_bound(total).ok()?;
    for (data, weight) in entries {
        pick -= weight;
        if pick < 0 {
            return Some(data);
        }
    }
    None
}

/// A `score` provider's target holder, as `ScoreboardNameProviders.CODEC`
/// reads it: `either(INLINE, TYPED)`, so a bare string is the inline
/// *context* form (an `EntityTarget` name whose holder the host resolves),
/// and the typed forms are `{"type":"fixed","name":…}` (a holder name) and
/// `{"type":"context","target":…}`.
fn score_name<R: RandomSource, H: ProviderHost<R>>(host: &H, target: &Value) -> Option<String> {
    match target {
        Value::String(name) => host.score_holder(name),
        Value::Object(_) => match provider_type(target) {
            "fixed" => target["name"].as_str().map(str::to_owned),
            "context" => host.score_holder(target["target"].as_str()?),
            _ => None,
        },
        _ => None,
    }
}

/// The tag a `storage` provider's `StoredNumberAccess` reads: the first
/// `NbtPath` match in the captured command storage's compound for `storage`,
/// when the place captured one (see [`LootPlace::storage`]).
fn storage_tag<'p>(place: Option<&'p LootPlace>, v: &Value) -> Option<&'p Tag> {
    let id = v["storage"].as_str()?;
    let path = v["path"].as_str()?;
    let root = place?.storage.as_ref()?.get(id)?;
    nbt_path_get(root, path)
}

/// `StoredNumberAccess.getNumericTag`'s path read, over the shapes a storage
/// provider names: dotted compound keys (bare or quoted) with optional
/// `[index]` list steps. The full `NbtPath` grammar (wildcards, filters,
/// recursion) is not evaluated: an unsupported path reads as no match, so
/// the provider uses its fallback, as it does for a missing value.
fn nbt_path_get<'a>(root: &'a Tag, path: &str) -> Option<&'a Tag> {
    if path.is_empty() {
        return Some(root);
    }
    let bytes = path.as_bytes();
    let mut i = 0;
    let mut cur = root;
    let mut first = true;
    while i < bytes.len() {
        if !first {
            if bytes[i] != b'.' {
                return None;
            }
            i += 1;
            if i >= bytes.len() {
                return None;
            }
        }
        first = false;
        if bytes[i] != b'[' {
            let key = if bytes[i] == b'"' || bytes[i] == b'\'' {
                let quote = bytes[i];
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
                if i >= bytes.len() {
                    return None;
                }
                let key = path[start..i].to_owned();
                i += 1;
                key
            } else {
                let start = i;
                while i < bytes.len() && bytes[i] != b'.' && bytes[i] != b'[' {
                    i += 1;
                }
                if start == i {
                    return None;
                }
                path[start..i].to_owned()
            };
            cur = cur.get(&key)?;
        }
        while i < bytes.len() && bytes[i] == b'[' {
            i += 1;
            let start = i;
            if i < bytes.len() && bytes[i] == b'-' {
                i += 1;
            }
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if start == i || i >= bytes.len() || bytes[i] != b']' {
                return None;
            }
            let index: i32 = path[start..i].parse().ok()?;
            i += 1;
            let Tag::List(items) = cur else { return None };
            let idx = if index < 0 {
                items.len() as i32 + index
            } else {
                index
            };
            if idx < 0 || idx as usize >= items.len() {
                return None;
            }
            cur = &items[idx as usize];
        }
    }
    Some(cur)
}

/// `Number.intValue` of a numeric tag.
fn tag_int_value(tag: &Tag) -> Option<i32> {
    Some(match tag {
        Tag::Byte(v) => i32::from(*v),
        Tag::Short(v) => i32::from(*v),
        Tag::Int(v) => *v,
        Tag::Long(v) => *v as i32,
        Tag::Float(bits) => f32::from_bits(*bits) as i32,
        Tag::Double(bits) => f64::from_bits(*bits) as i32,
        _ => return None,
    })
}

/// `Number.floatValue` of a numeric tag.
fn tag_float_value(tag: &Tag) -> Option<f32> {
    Some(match tag {
        Tag::Byte(v) => f32::from(*v),
        Tag::Short(v) => f32::from(*v),
        Tag::Int(v) => *v as f32,
        Tag::Long(v) => *v as f32,
        Tag::Float(bits) => f32::from_bits(*bits),
        Tag::Double(bits) => f64::from_bits(*bits) as f32,
        _ => return None,
    })
}

/// The environment attribute value a place captured for `id` (with or without
/// its `minecraft:` namespace), when it captured one.
fn environment_sample<'p>(place: Option<&'p LootPlace>, id: &str) -> Option<&'p EnvValue> {
    let path = id.strip_prefix("minecraft:").unwrap_or(id);
    place?
        .environment_attributes
        .as_ref()?
        .iter()
        .find(|(name, _)| name == path)
        .map(|(_, value)| value)
}

/// `WeatherCheck.test`: each present field must equal the level's, and a roll
/// with no captured level fails.
pub fn weather_check_matches(c: &Value, place: Option<&LootPlace>) -> bool {
    let Some(level) = place.and_then(|p| p.level.as_ref()) else {
        return false;
    };
    // A missing flag is unconstrained; a present one must be a boolean equal
    // to the level's (a non-boolean is not decoded by vanilla's codec).
    for (key, want) in [("raining", level.raining), ("thundering", level.thundering)] {
        match c.get(key) {
            None => {}
            Some(flag) => match flag.as_bool() {
                Some(flag) if flag == want => {}
                _ => return false,
            },
        }
    }
    true
}

/// `TimeCheck.test`: the named clock's total ticks (0 for a clock the captured
/// place has not met), reduced by `period` when one is given, cast to an int
/// and tested against `value`. A captured place with no clocks fails, as does
/// a zero period (vanilla's `%` throws there).
pub fn time_check_matches<R: RandomSource, H: ProviderHost<R>>(
    host: &mut H,
    c: &Value,
    place: Option<&LootPlace>,
) -> bool {
    let Some(place) = place else { return false };
    let Some(clock) = c["clock"].as_str() else {
        return false;
    };
    if c["value"].is_null() {
        return false;
    }
    let Some(clocks) = place.clocks.as_ref() else {
        return false;
    };
    let name = provider_id(clock);
    let total = clocks
        .iter()
        .find(|(n, _)| n == &name)
        .map_or(0, |(_, t)| *t);
    // A present period must parse (and be nonzero, as vanilla's `%` throws
    // there); only an absent one leaves the total unreduced.
    let value = match c.get("period") {
        None => total,
        Some(period) => match period.as_i64() {
            Some(0) | None => return false,
            Some(period) => total % period,
        },
    };
    let Some(_read) = enter_read() else {
        return false;
    };
    provider_range_matches(
        host,
        &c["value"],
        |_| Some(value as i32),
        |host, bound| int_range_provider(host, Some(place), bound),
    )
}

/// `EntityHasScoreCondition.test`: the target entity's holder must carry a
/// score in range for every listed objective; a missing objective or score
/// fails. Bounds outside plain integers are not ranges this test accepts.
pub fn entity_scores_matches(c: &Value, holder: Option<&str>, place: Option<&LootPlace>) -> bool {
    let Some(holder) = holder else { return false };
    let Some(board) = place.and_then(|p| p.scoreboard.as_deref()) else {
        return false;
    };
    c["scores"].as_object().is_some_and(|tests| {
        tests.iter().all(|(objective, range)| {
            let numeric = range.as_i64().is_some()
                || range.as_object().is_some_and(|bounds| {
                    bounds.iter().all(|(key, value)| {
                        matches!(key.as_str(), "min" | "max") && value.as_i64().is_some()
                    })
                });
            numeric
                && board
                    .score(holder, objective)
                    .is_some_and(|s| int_bounds(range, s))
        })
    })
}

/// `EnvironmentAttributeCheck.test`: the level's sampled value of the named
/// attribute equals the expected value, read through the attribute's own
/// value codec (an unregistered attribute or an out-of-range expected value
/// fails, as its codec refuses them).
pub fn environment_attribute_matches(c: &Value, place: Option<&LootPlace>) -> bool {
    let Some(id) = c["attribute"].as_str() else {
        return false;
    };
    let Some(attribute) = crate::environment_attributes::attribute(id) else {
        return false;
    };
    let Some(sampled) = environment_sample(place, id) else {
        return false;
    };
    let Ok(expected) = attribute.parse_value(&c["value"]) else {
        return false;
    };
    // Java `equals` on the boxed value: floats by their bits (NaN equals NaN,
    // -0.0 differs from 0.0), as `Value`'s derived equality would not.
    fn bits(a: &[f32], b: &[f32]) -> bool {
        a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits())
    }
    match (sampled, &expected) {
        (EnvValue::Bool(a), EnvValue::Bool(b)) => a == b,
        (EnvValue::TriState(a), EnvValue::TriState(b)) => a == b,
        (EnvValue::Float(a), EnvValue::Float(b)) => a.to_bits() == b.to_bits(),
        (EnvValue::Rgb(a), EnvValue::Rgb(b)) => bits(a, b),
        (EnvValue::Argb(a), EnvValue::Argb(b)) => bits(a, b),
        (EnvValue::Other(a), EnvValue::Other(b)) => a == b,
        _ => false,
    }
}

/// Vanilla's provider ranges decode a provider point first, or a line
/// with optional bounds. For a line, sample the subject first, then the
/// minimum, and only sample the maximum if the minimum passed.
fn provider_range_matches<H, T: PartialOrd>(
    host: &mut H,
    range: &Value,
    subject: impl FnOnce(&mut H) -> Option<T>,
    eval: impl Fn(&mut H, &Value) -> Option<T>,
) -> bool {
    if let Some(line) = range.as_object()
        && !line.contains_key("type")
    {
        if !line.keys().all(|key| matches!(key.as_str(), "min" | "max")) {
            return false;
        }
        if line.is_empty() {
            return true;
        }
        let Some(subject) = subject(host) else {
            return false;
        };
        return line
            .get("min")
            .is_none_or(|v| eval(host, v).is_some_and(|x| subject >= x))
            && line
                .get("max")
                .is_none_or(|v| eval(host, v).is_some_and(|x| subject <= x));
    }
    let Some(subject) = subject(host) else {
        return false;
    };
    eval(host, range).is_some_and(|point| subject == point)
}

fn int_range_provider<R: RandomSource, H: ProviderHost<R>>(
    host: &mut H,
    place: Option<&LootPlace>,
    provider: &Value,
) -> Option<i32> {
    // Keep the integer range codec strict for literal points and bounds.
    if provider.is_number() {
        return i32::try_from(provider.as_i64()?).ok();
    }
    eval_int_provider(host, place, provider)
}

pub fn int_value_check_matches<R: RandomSource, H: ProviderHost<R>>(
    host: &mut H,
    c: &Value,
    place: Option<&LootPlace>,
) -> bool {
    let Some(_read) = enter_read() else {
        return false;
    };
    provider_range_matches(
        host,
        &c["test"],
        |host| eval_int_provider(host, place, &c["value"]),
        |host, bound| int_range_provider(host, place, bound),
    )
}

pub fn float_value_check_matches<R: RandomSource, H: ProviderHost<R>>(
    host: &mut H,
    c: &Value,
    place: Option<&LootPlace>,
) -> bool {
    let Some(_read) = enter_read() else {
        return false;
    };
    provider_range_matches(
        host,
        &c["test"],
        |host| eval_float_provider(host, place, &c["value"]),
        |host, bound| eval_float_provider(host, place, bound),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use horizon_core::random::LegacyRandom;
    use serde_json::json;

    /// A host with no place facts: conditions read as JSON bools, no holders.
    struct Stub {
        random: LegacyRandom,
        ints: HashMap<String, Value>,
        floats: HashMap<String, Value>,
    }
    impl Stub {
        fn new() -> Self {
            Self {
                random: LegacyRandom::new(1),
                ints: HashMap::new(),
                floats: HashMap::new(),
            }
        }
        /// The safe read (`getInt`): thrown providers read 0.
        fn int(&mut self, v: &Value) -> Option<i32> {
            eval_int_provider(self, None, v)
        }
        /// The unsafe read (`getIntUnsafe`): thrown providers are `Threw`.
        fn int_unsafe(&mut self, v: &Value) -> Result<i32, Fail> {
            int_at(self, None, v, 0)
        }
        /// The safe float read (`getFloat`): thrown or non-finite reads 0.0.
        fn float(&mut self, v: &Value) -> Option<f32> {
            eval_float_provider(self, None, v)
        }
    }
    impl ProviderHost<LegacyRandom> for Stub {
        fn rand(&mut self) -> &mut LegacyRandom {
            &mut self.random
        }
        fn enchant_level(&self) -> i32 {
            0
        }
        fn score_holder(&self, _target: &str) -> Option<String> {
            None
        }
        fn eval_condition(&mut self, c: &Value) -> bool {
            c.as_bool().unwrap_or(false)
        }
        fn int_providers(&self) -> &HashMap<String, Value> {
            &self.ints
        }
        fn float_providers(&self) -> &HashMap<String, Value> {
            &self.floats
        }
    }

    fn binary(ty: &str, left: i32, right: i32) -> Value {
        json!({"type": ty,
            "left": {"type": "minecraft:constant", "value": left},
            "right": {"type": "minecraft:constant", "value": right}})
    }

    /// Java `Math.floorDiv`/`floorMod`: the quotient rounds toward negative
    /// infinity and the remainder takes the divisor's sign.
    #[test]
    fn floor_division_and_modulus_follow_java() {
        let mut stub = Stub::new();
        for (ty, a, b, want) in [
            ("floor_div", -7, 2, -4),
            ("floor_div", 7, -2, -4),
            ("floor_div", 7, 2, 3),
            ("floor_mod", -7, 2, 1),
            ("floor_mod", 7, -2, -1),
            ("floor_mod", 7, 2, 1),
            ("floor_mod", 7, -1, 0),
        ] {
            assert_eq!(stub.int(&binary(ty, a, b)), Some(want), "{ty}({a}, {b})");
        }
        assert!(matches!(
            stub.int_unsafe(&binary("floor_div", i32::MIN, -1)),
            Err(Fail::Threw)
        ));
        assert!(matches!(
            stub.int_unsafe(&binary("floor_div", 1, 0)),
            Err(Fail::Threw)
        ));
        assert_eq!(
            stub.int(&binary("floor_div", 1, 0)),
            Some(0),
            "the safe read"
        );
    }

    /// The `*Exact` providers refuse overflow instead of wrapping; the safe
    /// read (`IntRangePredicate.test` through `getInt`) catches that throw
    /// and reads 0.
    #[test]
    fn exact_arithmetic_refuses_overflow() {
        let mut stub = Stub::new();
        let pow = |base: i32, exp: i32| {
            json!({"type": "minecraft:pow",
                "base": {"type": "minecraft:constant", "value": base},
                "exponent": {"type": "minecraft:constant", "value": exp}})
        };
        assert_eq!(stub.int(&pow(2, 10)), Some(1024));
        assert!(matches!(stub.int_unsafe(&pow(2, 31)), Err(Fail::Threw)));
        assert_eq!(stub.int(&pow(2, 31)), Some(0), "Math.powExact overflows");
        assert_eq!(stub.int(&pow(0, 0)), Some(0));
        assert_eq!(stub.int(&binary("sub", i32::MIN, 1)), Some(0));
        assert_eq!(
            stub.int(&binary("div", i32::MIN, -1)),
            Some(i32::MIN),
            "Java idiv wraps here"
        );
        assert_eq!(stub.int(&binary("div", 1, 0)), Some(0));
        let avg = json!({"type": "minecraft:avg", "inputs": [
            {"type": "minecraft:constant", "value": 1},
            {"type": "minecraft:constant", "value": 2}]});
        assert_eq!(stub.int(&avg), Some(1), "long division truncates");
        let abs_min = json!({"type": "minecraft:abs",
            "input": {"type": "minecraft:constant", "value": i32::MIN}});
        assert_eq!(stub.int(&abs_min), Some(0));
    }

    #[test]
    fn dispatcher_and_weighted_list_select() {
        let mut stub = Stub::new();
        let dispatcher = json!({"type": "minecraft:number_dispatcher",
            "cases": [
                {"condition": false, "value": {"type": "minecraft:constant", "value": 3}},
                {"condition": true, "value": {"type": "minecraft:constant", "value": 4}}],
            "default": {"type": "minecraft:constant", "value": 9}});
        assert_eq!(stub.int(&dispatcher), Some(4));
        let weighted = json!({"type": "minecraft:weighted_list",
            "distribution": [
                {"data": {"type": "minecraft:constant", "value": 6}, "weight": 1}]});
        assert_eq!(stub.int(&weighted), Some(6));
        // An empty weighted list throws IllegalStateException, which the safe
        // read does not catch: the condition fails.
        let empty = json!({"type": "minecraft:weighted_list", "distribution": []});
        assert!(matches!(stub.int_unsafe(&empty), Err(Fail::Failed)));
        assert_eq!(stub.int(&empty), None);
        // A negative weight fails even beside a positive total, and a
        // nonnumeric one fails instead of reading the default.
        let negative = json!({"type": "minecraft:weighted_list",
            "distribution": [
                {"data": {"type": "minecraft:constant", "value": 6}, "weight": -1},
                {"data": {"type": "minecraft:constant", "value": 7}, "weight": 2}]});
        assert_eq!(stub.int(&negative), None);
        let wordy = json!({"type": "minecraft:weighted_list",
            "distribution": [
                {"data": {"type": "minecraft:constant", "value": 6}, "weight": "1"}]});
        assert_eq!(stub.int(&wordy), None);
    }

    /// A `conditional` with no `on_false` and a `number_dispatcher` with no
    /// matching case and no `default` read the codec's exactly(0) defaults
    /// (0.0 for floats) instead of failing the provider.
    #[test]
    fn missing_optional_branches_read_zero() {
        let mut stub = Stub::new();
        let conditional = json!({"type": "minecraft:conditional", "condition": false,
            "on_true": {"type": "minecraft:constant", "value": 8}});
        assert_eq!(stub.int(&conditional), Some(0));
        assert_eq!(stub.float(&conditional), Some(0.0));
        let dispatcher = json!({"type": "minecraft:number_dispatcher",
            "cases": [{"condition": false,
                "value": {"type": "minecraft:constant", "value": 4}}]});
        assert_eq!(stub.int(&dispatcher), Some(0));
        assert_eq!(stub.float(&dispatcher), Some(0.0));
    }

    /// Float `mod` evaluates `right` first: a zero divisor yields NaN (the
    /// safe read gives 0.0) without evaluating `left`, so no draw is consumed.
    #[test]
    fn float_mod_by_zero_does_not_evaluate_left() {
        let mut stub = Stub::new();
        let m = json!({"type": "minecraft:mod",
            "left": {"type": "minecraft:uniform", "min": 0.0, "max": 100.0},
            "right": {"type": "minecraft:constant", "value": 0.0}});
        assert_eq!(stub.float(&m), Some(0.0));
        let uniform = json!({"type": "minecraft:uniform",
            "min": {"type": "minecraft:constant", "value": 0},
            "max": {"type": "minecraft:constant", "value": 1_000_000}});
        let mut fresh = Stub::new();
        assert_eq!(stub.int(&uniform), fresh.int(&uniform));
    }

    #[test]
    fn provider_points_bounds_and_short_circuit_order() {
        let mut stub = Stub::new();
        stub.ints.insert("demo:seven".into(), json!(7));
        assert!(int_value_check_matches(
            &mut stub,
            &json!({"value":7,"test":"demo:seven"}),
            None
        ));
        assert!(float_value_check_matches(
            &mut stub,
            &json!({"value":1.5,"test":{"min":{"type":"constant","value":1.5},"max":2.0}}),
            None
        ));
        let mut sampled = Vec::new();
        assert!(!provider_range_matches(
            &mut sampled,
            &json!({"min": 8,"max": 9}),
            |samples| {
                samples.push(7);
                Some(7)
            },
            |samples, bound| {
                let x = bound.as_i64()?;
                samples.push(x);
                Some(x)
            },
        ));
        assert_eq!(sampled, [7, 8]);
        assert!(provider_range_matches(
            &mut sampled,
            &json!({}),
            |_| -> Option<i64> { panic!("unbounded check sampled the subject") },
            |_, _| unreachable!(),
        ));
    }

    /// Malformed range bounds fail instead of reading as absent, an
    /// unrepresentable uniform width fails instead of overflowing, and a
    /// binomial past the work budget fails closed.
    #[test]
    fn strict_ranges_and_bounded_provider_work() {
        let mut stub = Stub::new();
        let mut int_check =
            |test| int_value_check_matches(&mut stub, &json!({"value":7,"test":test}), None);
        assert!(!int_check(json!({"min": "8"})));
        assert!(int_check(json!({"min": 7})));
        assert!(int_check(json!({"max": 8})));
        assert!(!int_check(json!(8)));
        let wide = json!({"type": "minecraft:uniform",
            "min": {"type": "minecraft:constant", "value": 0},
            "max": {"type": "minecraft:constant", "value": i32::MAX}});
        assert_eq!(stub.int(&wide), None);
        let binomial = json!({"type": "minecraft:binomial",
            "n": {"type": "minecraft:constant", "value": 100_000},
            "p": {"type": "minecraft:constant", "value": 1.0}});
        assert_eq!(stub.int(&binomial), None);
    }

    /// A storage path reads compound keys and list indices; anything else is
    /// no match.
    #[test]
    fn storage_paths_read_keys_and_indices() {
        use horizon_core::nbt::Tag;
        let root = Tag::compound([
            ("nested", Tag::compound([("value", Tag::Int(7))])),
            ("list", Tag::List(vec![Tag::Int(1), Tag::Long(2)])),
        ]);
        assert_eq!(nbt_path_get(&root, "nested.value"), Some(&Tag::Int(7)));
        assert_eq!(nbt_path_get(&root, "list[1]"), Some(&Tag::Long(2)));
        assert_eq!(nbt_path_get(&root, "list[-1]"), Some(&Tag::Long(2)));
        assert_eq!(nbt_path_get(&root, "missing"), None);
        assert_eq!(nbt_path_get(&root, "list[*]"), None);
        assert_eq!(tag_int_value(&Tag::Long(2)), Some(2));
        assert_eq!(tag_int_value(&Tag::Double(f64::to_bits(2.9))), Some(2));
    }
}
