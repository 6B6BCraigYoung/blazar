/// For replaceable snapshots only. A notification during a fetch invalidates
/// that fetch, but any number of notifications need just one follow-up.
#[derive(Default)]
pub(crate) enum RefreshGate {
    #[default]
    Idle,
    Fetching,
    Queued,
}

impl RefreshGate {
    fn begin(&mut self) -> bool {
        if matches!(self, Self::Idle) {
            *self = Self::Fetching;
            true
        } else {
            *self = Self::Queued;
            false
        }
    }

    fn again(&mut self) -> bool {
        let queued = matches!(self, Self::Queued);
        *self = if queued { Self::Fetching } else { Self::Idle };
        queued
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) async fn refresh<F: std::future::Future<Output = ()>>(
    gate: leptos::prelude::StoredValue<RefreshGate>,
    fetch: impl Fn() -> F,
) {
    use leptos::prelude::*;

    if gate.try_update_value(RefreshGate::begin) != Some(true) {
        return;
    }
    // Dropping a scoped task cancels its fetch. Never leave its gate busy.
    struct Reset(StoredValue<RefreshGate>);
    impl Drop for Reset {
        fn drop(&mut self) {
            let _ = self.0.try_set_value(RefreshGate::Idle);
        }
    }
    let _reset = Reset(gate);
    loop {
        fetch().await;
        if gate.try_update_value(RefreshGate::again) != Some(true) {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::RefreshGate;

    #[test]
    fn burst_triggers_one_follow_up_even_if_the_first_request_failed() {
        let mut gate = RefreshGate::default();
        assert!(gate.begin());
        for _ in 0..50 {
            assert!(!gate.begin());
        }
        assert!(gate.again());
        assert!(!gate.again());
        assert!(gate.begin());
    }

    #[test]
    fn events_during_the_follow_up_are_not_lost_or_shared_across_resources() {
        let mut state = RefreshGate::default();
        let mut accounts = RefreshGate::default();
        assert!(state.begin());
        assert!(!state.begin());
        assert!(state.again());
        assert!(accounts.begin());
        assert!(!state.begin());
        assert!(!accounts.again());
        assert!(state.again());
        assert!(!state.again());
    }
}
