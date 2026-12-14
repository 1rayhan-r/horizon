//! Context number providers (`ContextIntProvider` / `ContextFloatProvider`)
//! and the loot conditions that read level facts (weather, world clocks,
//! scoreboard scores, environment attributes), shared by both loot engines
//! (`super::Context::condition` and the items engine's `LootContext::condition`)
//! through the [`ProviderHost`] trait each engine answers.
//!
//! Vanilla reads a provider with `getIntUnsafe`/`getFloatUnsafe`, which throw
//! `ArithmeticException` on overflow, division by zero and the like. Neither
//! loot engine has a throw path (a bad provider elsewhere already reads as 0),
//! so an erroring or unsupported provider here is `None`: the condition fails
//! closed, and a registered provider id nobody loaded is `None` too. The
//! arithmetic mirrors the `/execute store …` compute evaluator's
//! (`commands/compute.rs`), which is the same javap-derived semantics.
//!
//! Facts of the level come from the roll's captured [`LootPlace`] (see
//! [`super::with_native_loot_place`]): with no captured place the weather,
//! clock, scoreboard and environment facts are uncaptured and those checks
//! fail, except that a `score`/`storage` provider then reads its `fallback`, as
//! it does for a missing score. The `storage` provider never reaches command
//! storage (a loot place carries none), so it always reads its fallback.
use super::{LootPlace, int_bounds, level_value, next_int};
use crate::environment_attributes::Value as EnvValue;
use horizon_core::random::RandomSource;
use serde_json::Value;
use std::collections::HashMap;

/// Recursion guard for nested providers, as the compute evaluator's.
const MAX_DEPTH: u32 = 64;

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

/// `ContextIntProvider.getIntUnsafe` of `v` in this roll; `None` where vanilla
/// throws or the provider reads a fact the roll did not capture.
pub fn eval_int_provider<R: RandomSource, H: ProviderHost<R>>(
    host: &mut H,
    place: Option<&LootPlace>,
    v: &Value,
) -> Option<i32> {
    int_at(host, place, v, 0)
}

fn int_at<R: RandomSource, H: ProviderHost<R>>(
    host: &mut H,
    place: Option<&LootPlace>,
    v: &Value,
    depth: u32,
) -> Option<i32> {
    if depth > MAX_DEPTH {
        return None;
    }
    let d = depth + 1;
    match v {
        Value::Number(n) => Some(
            n.as_i64()
                .unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64) as i32,
        ),
        Value::String(id) => {
            // Cloned: the recursive call mutably borrows the host.
            let def = host.int_providers().get(&provider_id(id))?.clone();
            int_at(host, place, &def, d)
        }
        Value::Object(_) => {
            let field = |host: &mut H, k: &str| match v.get(k) {
                Some(x) => int_at(host, place, x, d),
                None => None,
            };
            let inputs = |host: &mut H| -> Option<Vec<i32>> {
                let list: Vec<Value> = match v.get("inputs") {
                    Some(Value::Array(a)) => a.clone(),
                    Some(other) => vec![other.clone()],
                    None => Vec::new(),
                };
                list.iter().map(|x| int_at(host, place, x, d)).collect()
            };
            // `ContextIntProvider.longToIntSafe`.
            let safe = |x: i64| i32::try_from(x).ok();
            Some(match provider_type(v) {
                "constant" => field(host, "value")?,
                "uniform" => {
                    let min = field(host, "min")?;
                    let max = field(host, "max")?;
                    next_int(host.rand(), min, max)
                }
                "binomial" => {
                    let n = field(host, "n")?;
                    let p = float_at(host, place, v.get("p")?, d)?;
                    if !p.is_finite() {
                        return None;
                    }
                    (0..n).filter(|_| host.rand().next_float() < p).count() as i32
                }
                "score" => {
                    let objective = v["score"].as_str()?;
                    let holder = score_name(host, &v["target"])?;
                    match place
                        .and_then(|p| p.scoreboard.as_deref())
                        .and_then(|b| b.score(&holder, objective))
                    {
                        Some(score) => score,
                        None => int_at(host, place, v.get("fallback")?, d)?,
                    }
                }
                "storage" => int_at(host, place, v.get("fallback")?, d)?,
                "environment_attribute" => {
                    let id = v["attribute"].as_str()?;
                    // Only the `integer` attribute type converts to int in
                    // vanilla; every attribute Horizon registers is another
                    // type, whose `toInt` throws.
                    let _ = (id, place);
                    return None;
                }
                "from_float" => {
                    let f = float_at(host, place, v.get("input")?, d)?;
                    // `ContextIntProvider.floatToIntSafe`.
                    if !f.is_finite() {
                        return None;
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
                        return None;
                    }
                    let sum: i64 = xs.iter().map(|&x| i64::from(x)).sum();
                    safe(sum / xs.len() as i64)?
                }
                "max" => inputs(host)?.into_iter().fold(i32::MIN, i32::max),
                "min" => inputs(host)?.into_iter().fold(i32::MAX, i32::min),
                "sub" => {
                    let a = field(host, "left")?;
                    let b = field(host, "right")?;
                    a.checked_sub(b)?
                }
                "div" | "mod" | "floor_div" | "floor_mod" => {
                    let ty = provider_type(v);
                    let a = field(host, "left")?;
                    let b = field(host, "right")?;
                    if b == 0 {
                        return None;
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
                                return None;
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
                        return None;
                    }
                    base.checked_pow(exp as u32)?
                }
                "abs" => field(host, "input")?.checked_abs()?,
                "negate" => field(host, "input")?.checked_neg()?,
                "conditional" => {
                    let branch = if host.eval_condition(v.get("condition")?) {
                        v.get("on_true")?
                    } else {
                        v.get("on_false")?
                    };
                    int_at(host, place, branch, d)?
                }
                "number_dispatcher" => {
                    let selected = dispatcher_branch(host, v)?;
                    int_at(host, place, selected, d)?
                }
                "weighted_list" => {
                    let picked = weighted_pick(host, v)?;
                    int_at(host, place, picked, d)?
                }
                _ => return None,
            })
        }
        _ => None,
    }
}

/// `ContextFloatProvider.getFloatUnsafe` of `v` in this roll; `None` under the
/// same fail-closed rule as [`eval_int_provider`].
pub fn eval_float_provider<R: RandomSource, H: ProviderHost<R>>(
    host: &mut H,
    place: Option<&LootPlace>,
    v: &Value,
) -> Option<f32> {
    float_at(host, place, v, 0)
}

fn float_at<R: RandomSource, H: ProviderHost<R>>(
    host: &mut H,
    place: Option<&LootPlace>,
    v: &Value,
    depth: u32,
) -> Option<f32> {
    if depth > MAX_DEPTH {
        return None;
    }
    let d = depth + 1;
    match v {
        Value::Number(n) => Some(n.as_f64().unwrap_or(0.0) as f32),
        Value::String(id) => {
            let def = host.float_providers().get(&provider_id(id))?.clone();
            float_at(host, place, &def, d)
        }
        Value::Object(_) => {
            let field = |host: &mut H, k: &str| match v.get(k) {
                Some(x) => float_at(host, place, x, d),
                None => None,
            };
            let inputs = |host: &mut H| -> Option<Vec<f32>> {
                let list: Vec<Value> = match v.get("inputs") {
                    Some(Value::Array(a)) => a.clone(),
                    Some(other) => vec![other.clone()],
                    None => Vec::new(),
                };
                list.iter().map(|x| float_at(host, place, x, d)).collect()
            };
            Some(match provider_type(v) {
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
                "enchantment_level" => level_value(&v["amount"], host.enchant_level()),
                "environment_attribute" => {
                    let id = v["attribute"].as_str()?;
                    let sampled = environment_sample(place, id)?;
                    match sampled {
                        EnvValue::Float(f) => *f,
                        // Only float/angle attribute types convert; the rest throw.
                        _ => return None,
                    }
                }
                "storage" => float_at(host, place, v.get("fallback")?, d)?,
                "from_int" => {
                    let x = int_at(host, place, v.get("input")?, d)?;
                    x as f32
                }
                "add" => inputs(host)?.iter().fold(0.0f32, |a, &x| a + x),
                "mul" => inputs(host)?.iter().fold(1.0f32, |a, &x| a * x),
                "avg" => {
                    let xs = inputs(host)?;
                    xs.iter().fold(0.0f32, |a, &x| a + x) / xs.len() as f32
                }
                "length" => inputs(host)?.iter().fold(0.0f32, |a, &x| a + x * x).sqrt(),
                "max" => inputs(host)?.into_iter().fold(-f32::MAX, f32::max),
                "min" => inputs(host)?.into_iter().fold(f32::MAX, f32::min),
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
                    let a = field(host, "left")?;
                    let b = field(host, "right")?;
                    if b == 0.0 { f32::NAN } else { a % b }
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
                    let branch = if host.eval_condition(v.get("condition")?) {
                        v.get("on_true")?
                    } else {
                        v.get("on_false")?
                    };
                    float_at(host, place, branch, d)?
                }
                "number_dispatcher" => {
                    let selected = dispatcher_branch(host, v)?;
                    float_at(host, place, selected, d)?
                }
                "weighted_list" => {
                    let picked = weighted_pick(host, v)?;
                    float_at(host, place, picked, d)?
                }
                _ => return None,
            })
        }
        _ => None,
    }
}

/// The branch a `number_dispatcher` selects: the first case whose condition
/// holds, else its `default`. Cases test in order, as vanilla's.
fn dispatcher_branch<'v, R: RandomSource, H: ProviderHost<R>>(
    host: &mut H,
    v: &'v Value,
) -> Option<&'v Value> {
    for case in v["cases"].as_array().into_iter().flatten() {
        let holds = case
            .get("condition")
            .is_some_and(|c| host.eval_condition(c));
        if holds {
            return case.get("value");
        }
    }
    v.get("default")
}

/// The entry a `weighted_list` distribution draws. `WeightedList.getRandomOrThrow`
/// throws on an empty or all-nonpositive list.
fn weighted_pick<'v, R: RandomSource, H: ProviderHost<R>>(
    host: &mut H,
    v: &'v Value,
) -> Option<&'v Value> {
    let entries: Vec<(&Value, i32)> = v["distribution"]
        .as_array()?
        .iter()
        .map(|e| {
            Some((
                e.get("data")?,
                i32::try_from(e["weight"].as_i64().unwrap_or(1)).unwrap_or(i32::MIN),
            ))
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

/// A `score` provider's target holder: a fixed name (a bare string, or
/// `{"type":"fixed","name":…}`), or the holder of a context entity
/// (`{"type":"context","target":…}`).
fn score_name<R: RandomSource, H: ProviderHost<R>>(host: &H, target: &Value) -> Option<String> {
    match target {
        Value::String(name) => Some(name.clone()),
        Value::Object(_) => match provider_type(target) {
            "fixed" => target["name"].as_str().map(str::to_owned),
            "context" => host.score_holder(target["target"].as_str()?),
            _ => None,
        },
        _ => None,
    }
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
    c["raining"].as_bool().is_none_or(|r| r == level.raining)
        && c["thundering"]
            .as_bool()
            .is_none_or(|t| t == level.thundering)
}

/// `TimeCheck.test`: the named clock's total ticks (0 for a clock the captured
/// place has not met), reduced by `period` when one is given, cast to an int
/// and tested against `value`. A captured place with no clocks fails, as does
/// a zero period (vanilla's `%` throws there).
pub fn time_check_matches(c: &Value, place: Option<&LootPlace>) -> bool {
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
    let value = match c["period"].as_i64() {
        Some(0) => return false,
        Some(period) => total % period,
        None => total,
    };
    int_bounds(&c["value"], value as i32)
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

/// `IntRangePredicate.test` of a provider's int, as the world engine's
/// `int_bounds` reads it (an exact value, or inclusive `min`/`max`).
pub fn int_range_matches(range: &Value, value: i32) -> bool {
    int_bounds(range, value)
}

/// `FloatRangePredicate.test` of a provider's float: an exact value compares
/// as an `f32` (the codec's), bounds inclusively.
pub fn float_range_matches(range: &Value, value: f32) -> bool {
    match range {
        Value::Number(n) => n.as_f64().is_some_and(|x| x as f32 == value),
        Value::Object(bounds) => {
            let bound = |k: &str| bounds.get(k).and_then(Value::as_f64).map(|x| x as f32);
            // A bound that is present but not a number is not a range.
            let malformed = ["min", "max"]
                .iter()
                .any(|k| bounds.get(*k).is_some_and(|b| !b.is_number()));
            !malformed
                && bound("min").is_none_or(|min| value >= min)
                && bound("max").is_none_or(|max| value <= max)
        }
        _ => false,
    }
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
        fn int(&mut self, v: &Value) -> Option<i32> {
            eval_int_provider(self, None, v)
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
        assert_eq!(stub.int(&binary("floor_div", i32::MIN, -1)), None);
        assert_eq!(stub.int(&binary("floor_div", 1, 0)), None);
    }

    /// The `*Exact` providers refuse overflow instead of wrapping.
    #[test]
    fn exact_arithmetic_refuses_overflow() {
        let mut stub = Stub::new();
        let pow = |base: i32, exp: i32| {
            json!({"type": "minecraft:pow",
                "base": {"type": "minecraft:constant", "value": base},
                "exponent": {"type": "minecraft:constant", "value": exp}})
        };
        assert_eq!(stub.int(&pow(2, 10)), Some(1024));
        assert_eq!(stub.int(&pow(2, 31)), None, "Math.powExact overflows");
        assert_eq!(stub.int(&pow(0, 0)), None);
        assert_eq!(stub.int(&binary("sub", i32::MIN, 1)), None);
        assert_eq!(
            stub.int(&binary("div", i32::MIN, -1)),
            Some(i32::MIN),
            "Java idiv wraps here"
        );
        let avg = json!({"type": "minecraft:avg", "inputs": [
            {"type": "minecraft:constant", "value": 1},
            {"type": "minecraft:constant", "value": 2}]});
        assert_eq!(stub.int(&avg), Some(1), "long division truncates");
        let abs_min = json!({"type": "minecraft:abs",
            "input": {"type": "minecraft:constant", "value": i32::MIN}});
        assert_eq!(stub.int(&abs_min), None);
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
        let empty = json!({"type": "minecraft:weighted_list", "distribution": []});
        assert_eq!(stub.int(&empty), None);
    }
}
