//! How old an input may be. runyard-master decides on what other processes found out
//! (runyard-scout: the queued jobs, the network check). An answer that is too old, or none, is not
//! taken as true: the callers turn Stale and Missing into the safe side (seats by turns, runners
//! offline), never into more seats.

/// An input with its age: fresh enough to act on, too old, or not there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input<T> {
    Fresh(T),
    Stale { value: T, age: u64 },
    Missing,
}

/// A value that was fresh when it was classified. Its field is private: the only way to make one
/// is [`classify`] and [`Input::fresh`], so a decision that takes a `Fresh` (seats by demand)
/// cannot be fed an answer that is too old or missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fresh<T>(T);

impl<T> Fresh<T> {
    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T> std::ops::Deref for Fresh<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> Input<T> {
    /// The value, only if it is fresh.
    pub fn fresh(self) -> Option<Fresh<T>> {
        match self {
            Input::Fresh(v) => Some(Fresh(v)),
            Input::Stale { .. } | Input::Missing => None,
        }
    }
}

/// `v` with its age in seconds, against the oldest it may be.
pub fn classify<T>(v: Option<(T, u64)>, max_age: u64) -> Input<T> {
    match v {
        None => Input::Missing,
        Some((value, age)) if age > max_age => Input::Stale { value, age },
        Some((value, _)) => Input::Fresh(value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn an_answer_is_fresh_up_to_its_limit() {
        assert_eq!(classify(Some(("ok", 900)), 900), Input::Fresh("ok"));
        assert_eq!(
            classify(Some(("ok", 901)), 900),
            Input::Stale {
                value: "ok",
                age: 901
            }
        );
        assert_eq!(classify::<&str>(None, 900), Input::Missing);
    }

    proptest! {
        // what is too old or missing is never given out as a value to act on
        #[test]
        fn only_a_fresh_answer_is_acted_on(age in 0u64..10_000, max in 0u64..10_000, there in any::<bool>()) {
            let got = classify(there.then_some((7u8, age)), max).fresh();
            prop_assert_eq!(got.is_some(), there && age <= max);
        }
    }
}
