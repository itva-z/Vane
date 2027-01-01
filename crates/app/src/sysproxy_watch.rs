//! 运行中系统代理归属判定。只产出提醒，不写回系统代理。

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchInput {
    pub running: bool,
    pub tun: bool,
    pub auto_on_connect: bool,
    pub owned: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchAlert {
    Clear,
    Hijacked,
}

pub fn evaluate(input: WatchInput) -> WatchAlert {
    if input.running && !input.tun && input.auto_on_connect && !input.owned {
        WatchAlert::Hijacked
    } else {
        WatchAlert::Clear
    }
}

pub fn transition(previous: WatchAlert, input: WatchInput) -> WatchAlert {
    let next = evaluate(input);
    if previous == next {
        previous
    } else {
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connected() -> WatchInput {
        WatchInput {
            running: true,
            tun: false,
            auto_on_connect: true,
            owned: true,
        }
    }

    #[test]
    fn takeover_then_external_rewrite_then_recover() {
        let mut state = evaluate(connected());
        assert_eq!(state, WatchAlert::Clear);

        state = transition(
            state,
            WatchInput {
                owned: false,
                ..connected()
            },
        );
        assert_eq!(state, WatchAlert::Hijacked);

        state = transition(state, connected());
        assert_eq!(state, WatchAlert::Clear);

        state = transition(
            state,
            WatchInput {
                owned: false,
                ..connected()
            },
        );
        assert_eq!(state, WatchAlert::Hijacked);
        state = transition(
            state,
            WatchInput {
                running: false,
                owned: false,
                ..connected()
            },
        );
        assert_eq!(state, WatchAlert::Clear);
    }

    #[test]
    fn idle_or_manual_or_tun_does_not_alert() {
        assert_eq!(
            evaluate(WatchInput {
                running: false,
                tun: false,
                auto_on_connect: true,
                owned: false,
            }),
            WatchAlert::Clear
        );
        assert_eq!(
            evaluate(WatchInput {
                running: true,
                tun: false,
                auto_on_connect: false,
                owned: false,
            }),
            WatchAlert::Clear
        );
        assert_eq!(
            evaluate(WatchInput {
                running: true,
                tun: true,
                auto_on_connect: true,
                owned: false,
            }),
            WatchAlert::Clear
        );
    }

    #[test]
    fn repeated_hijack_keeps_the_same_alert() {
        let hijacked = WatchInput {
            owned: false,
            ..connected()
        };
        let first = evaluate(hijacked);
        let second = transition(first, hijacked);
        assert_eq!(first, WatchAlert::Hijacked);
        assert_eq!(second, WatchAlert::Hijacked);
    }
}
