use serde::de::Error;
use serde::{Deserialize, Deserializer, Serialize};

use crate::engine::book::Book;
use crate::engine::event::Event;
use crate::key::Key;

/// Called on every event in turn, after `book` has taken it in. Must not block: exits wait
/// for it too.
pub trait Strategy {
    fn on_event(&mut self, event: &Event, book: &Book, orders: &mut Vec<Order>);
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Order {
    Buy {
        mint: Key,
        lamports: u64,
        exit: Exit,
    },
    /// Sells the whole position.
    Sell {
        mint: Key,
    },
}

/// Rules the engine closes a position by. Prices are shares: 0.2 is 20%. In settings every rule
/// is given, `null` for none.
#[derive(Clone, Copy, PartialEq, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Exit {
    /// Fall from the entry price.
    #[serde(deserialize_with = "fall")]
    pub stop: Option<f64>,
    /// Rise from the entry price.
    #[serde(deserialize_with = "positive")]
    pub take: Option<f64>,
    /// Fall from the highest price since the entry.
    #[serde(deserialize_with = "fall")]
    pub trailing: Option<f64>,
    #[serde(deserialize_with = "positive")]
    pub timeout_ms: Option<f64>,
}

fn positive<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<f64>, D::Error> {
    match Option::deserialize(deserializer)? {
        Some(value) if value <= 0.0 => Err(D::Error::custom(format!("{value} is not above zero"))),
        value => Ok(value),
    }
}

fn fall<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<f64>, D::Error> {
    match positive(deserializer)? {
        Some(share) if share >= 1.0 => Err(D::Error::custom(format!("{share} is not a share below 1"))),
        share => Ok(share),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_rules_are_all_given_and_in_range() {
        let exit = |stop: &str| {
            serde_json::from_str::<Exit>(&format!(r#"{{ {stop} "take": 2.0, "trailing": null, "timeout_ms": 1.0 }}"#))
        };
        assert_eq!(
            exit(r#""stop": 0.2,"#).unwrap(),
            Exit { stop: Some(0.2), take: Some(2.0), trailing: None, timeout_ms: Some(1.0) }
        );
        for stop in ["", r#""stop": 20,"#, r#""stop": -0.2,"#] {
            assert!(exit(stop).is_err(), "{stop}");
        }
    }
}
