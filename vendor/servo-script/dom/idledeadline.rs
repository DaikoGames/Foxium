/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! <https://w3c.github.io/requestidlecallback/#the-idledeadline-interface>

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::num::Finite;
use script_bindings::reflector::{Reflector, reflect_dom_object_with_proto};
use servo_base::cross_process_instant::CrossProcessInstant;
use time::Duration;

use crate::dom::bindings::codegen::Bindings::IdleDeadlineBinding::IdleDeadlineMethods;
use crate::dom::bindings::root::DomRoot;
use crate::dom::globalscope::GlobalScope;

/// How much work one idle callback may do before the deadline ends.
///
/// A browser with real idle detection gives the callback the time that is left
/// in the current idle period. Servo 0.8 has no idle detector, so Foxium gives
/// every callback this fixed budget, measured from the moment it starts. The
/// callback is always run from a task, never inside the code that scheduled it.
pub(crate) const IDLE_BUDGET: Duration = Duration::milliseconds(50);

#[dom_struct]
pub(crate) struct IdleDeadline {
    reflector_: Reflector,
    /// Whether the callback ran because its `timeout` expired.
    did_timeout: Cell<bool>,
    /// The instant at which the idle period ends.
    #[no_trace]
    end: CrossProcessInstant,
}

impl IdleDeadline {
    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        did_timeout: bool,
        end: CrossProcessInstant,
    ) -> DomRoot<Self> {
        let deadline = Box::new(IdleDeadline {
            reflector_: Reflector::new(),
            did_timeout: Cell::new(did_timeout),
            end,
        });
        reflect_dom_object_with_proto(cx, deadline, global, None)
    }
}

impl IdleDeadlineMethods<crate::DomTypeHolder> for IdleDeadline {
    /// <https://w3c.github.io/requestidlecallback/#dom-idledeadline-didtimeout>
    fn DidTimeout(&self) -> bool {
        self.did_timeout.get()
    }

    /// <https://w3c.github.io/requestidlecallback/#dom-idledeadline-timeremaining>
    fn TimeRemaining(&self) -> Finite<f64> {
        if self.did_timeout.get() {
            // The callback is late, so no time is left in the idle period.
            return Finite::wrap(0.0);
        }
        let remaining = self.end - CrossProcessInstant::now();
        Finite::wrap(remaining.whole_milliseconds().max(0) as f64)
    }
}
