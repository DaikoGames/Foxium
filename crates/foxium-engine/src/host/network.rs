//! G8 M7: bounded request lifecycle tracking in the host.
//!
//! The observer in `servo-net` gives one start event per network hop and one
//! final (or redirect) event per response, all with Servo's request id. This
//! module turns those events into the two bounded host messages:
//!
//! - [`PageEvent::Request`] on a start event, with the request id, the hop URL,
//!   the request headers (already made credential-free by the caller) and the
//!   block decision of the same rule list the page hook uses;
//! - [`PageEvent::Response`] on a response event, with the same request id and
//!   an optional `redirect_url` for a redirect hop.
//!
//! It also keeps the active set bounded and cleans it up on a final outcome,
//! a new document, a closed tab or host shutdown. A request that finished is
//! moved to a small bounded recent set, so a late duplicate of its final event
//! is dropped instead of being delivered twice. No history is kept.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use crate::observe::ObservedEvent;

use super::PageEvent;

/// The most requests the host tracks at the same time. A page with more
/// loads in flight than this loses the oldest record; its final events still
/// travel, because a response carries its own request id.
pub const MAX_ACTIVE: usize = 1024;
/// The most finished request ids remembered to drop late duplicates.
pub const MAX_RECENT: usize = 256;

struct ActiveRequest {
    tab_id: u64,
    seq: u64,
}

#[derive(Default)]
pub struct RequestTracker {
    active: HashMap<String, ActiveRequest>,
    by_seq: BTreeMap<u64, String>,
    next_seq: u64,
    recent: VecDeque<String>,
    recent_set: HashSet<String>,
}

impl RequestTracker {
    /// Records the start of one network hop. A redirect hop of the same
    /// logical request keeps its record. Returns `None` after the request has
    /// finished, so a late start cannot restart it.
    pub fn started(
        &mut self,
        event: &ObservedEvent,
        tab_id: u64,
        blocked: bool,
        headers: Vec<(String, String)>,
    ) -> Option<PageEvent> {
        let id = event.request.clone();
        if id.is_empty() || self.recent_set.contains(&id) {
            return None;
        }
        if let Some(entry) = self.active.get_mut(&id) {
            entry.tab_id = tab_id;
        } else {
            if self.active.len() >= MAX_ACTIVE {
                if let Some((_, oldest)) = self.by_seq.pop_first() {
                    self.active.remove(&oldest);
                }
            }
            let seq = self.next_seq;
            self.next_seq = self.next_seq.saturating_add(1);
            self.active.insert(id.clone(), ActiveRequest { tab_id, seq });
            self.by_seq.insert(seq, id.clone());
        }
        Some(PageEvent::Request {
            tab_id,
            request_id: id,
            method: event.method.clone(),
            url: event.url.clone(),
            destination: event.destination.clone(),
            main_frame: event.is_main_frame,
            redirect: event.redirects > 0,
            referrer: event.referrer.clone(),
            headers,
            blocked,
            at: event.at_ms,
        })
    }

    /// Records one response of a hop, or a redirect the stack will follow.
    /// A final outcome (a response, an error or an abort) removes the request
    /// from the active set and remembers its id for a while; a redirect hop
    /// keeps it active until the next hop or the final response.
    pub fn response(
        &mut self,
        event: &ObservedEvent,
        tab_id: u64,
        headers: Vec<(String, String)>,
    ) -> Option<PageEvent> {
        let id = event.request.clone();
        if id.is_empty() || self.recent_set.contains(&id) {
            return None;
        }
        let final_event = event.error.is_some() || event.aborted || event.redirect_url.is_none();
        if final_event {
            self.finish(&id);
        }
        Some(PageEvent::Response {
            tab_id,
            request_id: id,
            finished: true,
            method: event.method.clone(),
            url: event.url.clone(),
            destination: event.destination.clone(),
            main_frame: event.is_main_frame,
            redirects: event.redirects,
            status: event.status,
            status_text: event.status_text.clone(),
            url_list: event.url_list.clone(),
            headers,
            from_cache: event.from_cache,
            aborted: event.aborted,
            error: event.error.clone(),
            redirect_url: event.redirect_url.clone(),
            at: event.at_ms,
        })
    }

    /// Drops every active request of one closed tab. Other tabs stay.
    pub fn forget_tab(&mut self, tab_id: u64) {
        self.forget_active(tab_id);
    }

    /// Drops the active requests of a tab when a new top-level document
    /// starts. A late response still carries its own id and cannot complete a
    /// newer request.
    pub fn forget_requests(&mut self, tab_id: u64) {
        self.forget_active(tab_id);
    }

    fn forget_active(&mut self, tab_id: u64) {
        let ids: Vec<String> = self
            .active
            .iter()
            .filter(|(_, entry)| entry.tab_id == tab_id)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            self.remove_active(&id);
        }
    }

    fn finish(&mut self, id: &str) {
        self.remove_active(id);
        if self.recent_set.contains(id) {
            return;
        }
        if self.recent.len() >= MAX_RECENT {
            if let Some(old) = self.recent.pop_front() {
                self.recent_set.remove(&old);
            }
        }
        self.recent.push_back(id.to_string());
        self.recent_set.insert(id.to_string());
    }

    fn remove_active(&mut self, id: &str) {
        if let Some(entry) = self.active.remove(id) {
            self.by_seq.remove(&entry.seq);
        }
    }

    #[cfg(test)]
    fn active_count(&self) -> usize {
        self.active.len()
    }

    #[cfg(test)]
    fn active_for_tab(&self, tab_id: u64) -> usize {
        self.active
            .values()
            .filter(|entry| entry.tab_id == tab_id)
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observe::ObservedPhase;

    fn event(phase: ObservedPhase, id: &str, url: &str) -> ObservedEvent {
        ObservedEvent {
            phase,
            webview: "view".into(),
            pipeline: String::new(),
            request: id.into(),
            url: url.into(),
            referrer: String::new(),
            method: "GET".into(),
            destination: "script".into(),
            is_main_frame: false,
            redirects: 0,
            status: None,
            status_text: String::new(),
            headers: Vec::new(),
            url_list: Vec::new(),
            redirect_url: None,
            from_cache: false,
            aborted: false,
            error: None,
            at_ms: 1,
        }
    }

    fn started(tracker: &mut RequestTracker, id: &str, tab: u64) -> PageEvent {
        tracker
            .started(&event(ObservedPhase::Started, id, "http://127.0.0.1/a"), tab, false, Vec::new())
            .expect("a start event")
    }

    fn final_response(tracker: &mut RequestTracker, id: &str, tab: u64) -> Option<PageEvent> {
        let mut response = event(ObservedPhase::Response, id, "http://127.0.0.1/a");
        response.status = Some(200);
        tracker.response(&response, tab, Vec::new())
    }

    #[test]
    fn a_start_and_a_final_response_keep_one_request_id() {
        let mut tracker = RequestTracker::default();
        let start = started(&mut tracker, "id-one", 3);
        let response = final_response(&mut tracker, "id-one", 3).expect("a response");
        let PageEvent::Request { request_id: first, .. } = start else {
            panic!("expected a request event");
        };
        let PageEvent::Response { request_id: last, .. } = response else {
            panic!("expected a response event");
        };
        assert_eq!(first, "id-one");
        assert_eq!(last, first);
    }

    #[test]
    fn concurrent_requests_are_tracked_and_cleaned_up() {
        let mut tracker = RequestTracker::default();
        started(&mut tracker, "a", 1);
        started(&mut tracker, "b", 1);
        started(&mut tracker, "c", 2);
        assert_eq!(tracker.active_count(), 3);
        assert_eq!(tracker.active_for_tab(1), 2);
        final_response(&mut tracker, "a", 1);
        final_response(&mut tracker, "b", 1);
        final_response(&mut tracker, "c", 2);
        assert_eq!(tracker.active_count(), 0, "completed requests leave the active set");
    }

    #[test]
    fn closing_a_tab_drops_only_that_tabs_requests() {
        let mut tracker = RequestTracker::default();
        started(&mut tracker, "tab-one", 1);
        started(&mut tracker, "tab-two", 2);
        tracker.forget_tab(1);
        assert_eq!(tracker.active_count(), 1);
        assert_eq!(tracker.active_for_tab(2), 1);
    }

    #[test]
    fn a_new_document_cleans_up_the_old_documents_requests() {
        let mut tracker = RequestTracker::default();
        started(&mut tracker, "old-doc", 1);
        started(&mut tracker, "old-sub", 2);
        tracker.forget_requests(1);
        assert_eq!(tracker.active_for_tab(1), 0);
        assert_eq!(tracker.active_for_tab(2), 1, "another tab is untouched");
    }

    #[test]
    fn a_redirect_hop_keeps_the_request_active_until_the_final_response() {
        let mut tracker = RequestTracker::default();
        started(&mut tracker, "chain", 1);
        let mut redirect = event(ObservedPhase::Response, "chain", "http://127.0.0.1/a");
        redirect.status = Some(302);
        redirect.redirect_url = Some("http://127.0.0.1/b".into());
        let hop = tracker.response(&redirect, 1, Vec::new()).expect("a redirect");
        assert_eq!(tracker.active_count(), 1, "a redirect hop is not a completion");
        let PageEvent::Response { redirect_url, .. } = hop else {
            panic!("expected a response event");
        };
        assert_eq!(redirect_url.as_deref(), Some("http://127.0.0.1/b"));
        started(&mut tracker, "chain", 1);
        assert_eq!(tracker.active_count(), 1, "the next hop keeps the same request");
        final_response(&mut tracker, "chain", 1);
        assert_eq!(tracker.active_count(), 0);
    }

    #[test]
    fn a_duplicate_final_event_is_dropped() {
        let mut tracker = RequestTracker::default();
        started(&mut tracker, "dup", 1);
        assert!(final_response(&mut tracker, "dup", 1).is_some());
        assert!(final_response(&mut tracker, "dup", 1).is_none());
        assert!(tracker
            .started(&event(ObservedPhase::Started, "dup", "http://127.0.0.1/a"), 1, false, Vec::new())
            .is_none());
    }

    #[test]
    fn an_error_or_abort_removes_the_request() {
        let mut tracker = RequestTracker::default();
        started(&mut tracker, "failed", 1);
        let mut failure = event(ObservedPhase::Response, "failed", "http://127.0.0.1/a");
        failure.error = Some("Connect".into());
        assert!(tracker.response(&failure, 1, Vec::new()).is_some());
        assert_eq!(tracker.active_count(), 0);

        started(&mut tracker, "aborted", 1);
        let mut cancel = event(ObservedPhase::Response, "aborted", "http://127.0.0.1/a");
        cancel.aborted = true;
        assert!(tracker.response(&cancel, 1, Vec::new()).is_some());
        assert_eq!(tracker.active_count(), 0);
    }

    #[test]
    fn a_late_response_keeps_its_own_id_after_another_request() {
        let mut tracker = RequestTracker::default();
        started(&mut tracker, "slow", 1);
        started(&mut tracker, "fast", 1);
        let fast = final_response(&mut tracker, "fast", 1).expect("fast response");
        let PageEvent::Response { request_id, .. } = fast else {
            panic!("expected a response");
        };
        assert_eq!(request_id, "fast");
        let slow = final_response(&mut tracker, "slow", 1).expect("slow response");
        let PageEvent::Response { request_id, .. } = slow else {
            panic!("expected a response");
        };
        assert_eq!(request_id, "slow", "the late answer cannot complete the newer request");
    }

    #[test]
    fn the_active_set_stays_bounded() {
        let mut tracker = RequestTracker::default();
        for index in 0..(MAX_ACTIVE + 40) {
            started(&mut tracker, &format!("id-{index}"), 1);
        }
        assert_eq!(tracker.active_count(), MAX_ACTIVE);
        assert_eq!(tracker.active_for_tab(1), MAX_ACTIVE);
    }
}
