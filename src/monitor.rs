#![allow(unused_imports)] // imports used in run_cycle / run added in Task 6

use crate::config::{Config, SwitchConfig};
use crate::types::{Event, PortStats, PortStatsSource};
use crate::webhook::WebhookClient;
use std::collections::HashMap;
use std::sync::Arc;

/// Pure decision: given previous and new FCS counter, should we fire?
#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Fire { prev: u64, new: u64, delta: u64 },
    Baseline,
    NoChange,
    Decreased,
}

pub fn evaluate(prev: Option<u64>, new: u64) -> Decision {
    match prev {
        None => Decision::Baseline,
        Some(p) if new > p => Decision::Fire {
            prev: p,
            new,
            delta: new - p,
        },
        Some(p) if new == p => Decision::NoChange,
        Some(_) => Decision::Decreased,
    }
}

#[cfg(test)]
mod evaluate_tests {
    use super::*;

    #[test]
    fn first_sample_is_baseline() {
        assert_eq!(evaluate(None, 5), Decision::Baseline);
    }

    #[test]
    fn growth_fires_with_delta() {
        assert_eq!(
            evaluate(Some(10), 17),
            Decision::Fire {
                prev: 10,
                new: 17,
                delta: 7
            }
        );
    }

    #[test]
    fn equal_does_not_fire() {
        assert_eq!(evaluate(Some(10), 10), Decision::NoChange);
    }

    #[test]
    fn decrease_does_not_fire() {
        assert_eq!(evaluate(Some(10), 3), Decision::Decreased);
    }
}
