//! Reading `stop_sequence` from feeds that come from outside.
//!
//! GTFS asks only that it be a non-negative integer rising along the trip, so a
//! feed may number its stops past an `i32`: BMTC's start at 2553597249. What the
//! number means is the order of the stops, and the preprocessor has already put
//! them in that order. So a trip with a number we cannot serve is numbered 1 to n,
//! like the `sequenceNum` of its route-stop mapping, instead of failing the file
//! it is in. A trip whose numbers can all be served keeps them as they are.

use serde::de::{Deserialize, Deserializer, Error, Visitor};
use std::fmt;

/// A number that cannot be served. No feed means it: GTFS has no negative one.
const UNUSABLE: i32 = -1;

struct Sequence(i32);

impl<'de> Deserialize<'de> for Sequence {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct AnyNumber;

        impl Visitor<'_> for AnyNumber {
            type Value = Sequence;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a stop_sequence")
            }

            fn visit_i64<E: Error>(self, n: i64) -> Result<Sequence, E> {
                Ok(Sequence(
                    i32::try_from(n)
                        .ok()
                        .filter(|n| *n >= 0)
                        .unwrap_or(UNUSABLE),
                ))
            }

            fn visit_u64<E: Error>(self, n: u64) -> Result<Sequence, E> {
                Ok(Sequence(i32::try_from(n).unwrap_or(UNUSABLE)))
            }

            // an integer past u64 is read as a float too
            fn visit_f64<E: Error>(self, _: f64) -> Result<Sequence, E> {
                Ok(Sequence(UNUSABLE))
            }

            fn visit_str<E: Error>(self, _: &str) -> Result<Sequence, E> {
                Ok(Sequence(UNUSABLE))
            }
        }

        deserializer.deserialize_any(AnyNumber)
    }
}

/// `#[serde(deserialize_with)]` for a stop's sequence. Any number is read; the
/// stops it came with must then go through [`number_stops`]. None: the feed has
/// none.
pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<i32>, D::Error> {
    Ok(Option::<Sequence>::deserialize(deserializer)?.map(|s| s.0))
}

/// Number `stops`, in their order, 1 to n if any of them has a number that cannot
/// be served.
pub fn number_stops<T>(stops: &mut [T], sequence: impl Fn(&mut T) -> &mut Option<i32>) {
    if stops.iter_mut().any(|s| *sequence(s) == Some(UNUSABLE)) {
        for (n, stop) in (1..).zip(stops) {
            *sequence(stop) = Some(n);
        }
    }
}
