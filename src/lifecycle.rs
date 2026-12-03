//! Small, platform-independent lifecycle state machine.
#![allow(dead_code)] // Public API is ahead of its callers until the runtime slices land.

/// Resource lifecycle for runtime features.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lifecycle {
    Active,
    Suspended,
    Disabled,
}

impl Lifecycle {
    /// Attempt a lifecycle transition.
    ///
    /// Repeating the current state is a successful no-op.
    /// Disabled features may be enabled directly, but may not be suspended
    /// before they have been activated.
    pub fn transition(&mut self, next: Self) -> Result<(), InvalidTransition> {
        if *self == next {
            return Ok(());
        }

        let allowed = matches!(
            (*self, next),
            (Self::Disabled, Self::Active)
                | (Self::Active, Self::Suspended)
                | (Self::Active, Self::Disabled)
                | (Self::Suspended, Self::Active)
                | (Self::Suspended, Self::Disabled)
        );

        if !allowed {
            return Err(InvalidTransition {
                from: *self,
                to: next,
            });
        }

        *self = next;
        Ok(())
    }
}

/// A rejected lifecycle transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidTransition {
    pub from: Lifecycle,
    pub to: Lifecycle,
}

impl std::fmt::Display for InvalidTransition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "invalid lifecycle transition: {:?} -> {:?}",
            self.from, self.to
        )
    }
}

impl std::error::Error for InvalidTransition {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_can_be_activated() {
        let mut state = Lifecycle::Disabled;
        assert_eq!(state.transition(Lifecycle::Active), Ok(()));
        assert_eq!(state, Lifecycle::Active);
    }

    #[test]
    fn active_can_suspend_and_resume() {
        let mut state = Lifecycle::Active;
        assert_eq!(state.transition(Lifecycle::Suspended), Ok(()));
        assert_eq!(state, Lifecycle::Suspended);
        assert_eq!(state.transition(Lifecycle::Active), Ok(()));
        assert_eq!(state, Lifecycle::Active);
    }

    #[test]
    fn active_can_be_disabled() {
        let mut state = Lifecycle::Active;
        assert_eq!(state.transition(Lifecycle::Disabled), Ok(()));
        assert_eq!(state, Lifecycle::Disabled);
    }

    #[test]
    fn suspended_can_be_disabled() {
        let mut state = Lifecycle::Suspended;
        assert_eq!(state.transition(Lifecycle::Disabled), Ok(()));
        assert_eq!(state, Lifecycle::Disabled);
    }

    #[test]
    fn repeated_state_is_idempotent() {
        for state in [Lifecycle::Active, Lifecycle::Suspended, Lifecycle::Disabled] {
            let mut current = state;
            assert_eq!(current.transition(state), Ok(()));
            assert_eq!(current, state);
        }
    }

    #[test]
    fn disabled_cannot_suspend_directly() {
        let mut state = Lifecycle::Disabled;
        let error = state.transition(Lifecycle::Suspended).unwrap_err();
        assert_eq!(
            error,
            InvalidTransition {
                from: Lifecycle::Disabled,
                to: Lifecycle::Suspended,
            }
        );
        assert_eq!(state, Lifecycle::Disabled);
    }

    #[test]
    fn rejected_transition_does_not_mutate_state() {
        let mut state = Lifecycle::Disabled;
        assert!(state.transition(Lifecycle::Suspended).is_err());
        assert_eq!(state, Lifecycle::Disabled);
    }
}
