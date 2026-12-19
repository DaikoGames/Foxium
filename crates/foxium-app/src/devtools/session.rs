//! One developer tools session per browser tab.
//!
//! A session owns the request numbers of its tab and the small table of
//! requests that wait for an answer. The table is bounded: a frontend that
//! forgets its answers runs out of slots instead of growing without limit.
//!
//! A session lives while its tab lives. `Sessions::close` is called when the
//! tab closes, so no request table and no history outlive the tab.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use super::protocol::{self, Error, Method, MAX_REQUESTS_PER_SESSION};

/// What the frontend sends with a request, and what must come back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub tab: u64,
    pub id: u64,
    pub method: Method,
    /// The tag the answer must carry.
    pub tag: String,
}

/// The requests of one tab that wait for an answer.
#[derive(Debug, Default)]
pub struct Session {
    tab: Cell<u64>,
    next_id: Cell<u64>,
    pending: RefCell<BTreeMap<u64, Method>>,
    /// How many requests this session has made, for the panel's own counters.
    made: Cell<u64>,
    /// How many answers arrived for a request that was still waiting.
    answered: Cell<u64>,
}

impl Session {
    pub fn new(tab: u64) -> Self {
        Self {
            tab: Cell::new(tab),
            next_id: Cell::new(0),
            pending: RefCell::new(BTreeMap::new()),
            made: Cell::new(0),
            answered: Cell::new(0),
        }
    }

    pub fn tab(&self) -> u64 {
        self.tab.get()
    }

    pub fn made(&self) -> u64 {
        self.made.get()
    }

    pub fn answered(&self) -> u64 {
        self.answered.get()
    }

    pub fn pending(&self) -> usize {
        self.pending.borrow().len()
    }

    /// Starts one request. A full table refuses the request; nothing is sent.
    pub fn start(&self, method: Method) -> Result<Request, Error> {
        let mut pending = self.pending.borrow_mut();
        if pending.len() >= MAX_REQUESTS_PER_SESSION {
            return Err(Error::new(
                protocol::TOO_MANY_REQUESTS,
                format!("{MAX_REQUESTS_PER_SESSION} requests already wait for an answer"),
            ));
        }
        let id = self.next_id.get() + 1;
        self.next_id.set(id);
        pending.insert(id, method);
        self.made.set(self.made.get() + 1);
        let tag = method.tag(self.tab.get(), id);
        protocol::check_tag(&tag)?;
        Ok(Request {
            tab: self.tab.get(),
            id,
            method,
            tag,
        })
    }

    /// Matches an answer to its request. The request leaves the table, so a
    /// second answer with the same tag finds nothing.
    pub fn take(&self, tag: &str) -> Option<Method> {
        let parsed = protocol::parse_tag(tag).ok()?;
        if parsed.tab != self.tab.get() {
            return None;
        }
        let method = self.pending.borrow_mut().remove(&parsed.id)?;
        if method != parsed.method {
            // The tag names another method than the one that was asked. Put
            // nothing back: the request is gone and will time out by count.
            return None;
        }
        self.answered.set(self.answered.get() + 1);
        Some(method)
    }

    /// Drops every waiting request of this session.
    pub fn reset(&self) {
        self.pending.borrow_mut().clear();
    }
}

/// Every open session, by tab.
#[derive(Debug, Default)]
pub struct Sessions {
    open: RefCell<HashMap<u64, Rc<Session>>>,
}

impl Sessions {
    /// The session of `tab`, made on first use.
    pub fn open(&self, tab: u64) -> Rc<Session> {
        if let Some(session) = self.open.borrow().get(&tab) {
            return session.clone();
        }
        let session = Rc::new(Session::new(tab));
        self.open.borrow_mut().insert(tab, session.clone());
        session
    }

    pub fn find(&self, tab: u64) -> Option<Rc<Session>> {
        self.open.borrow().get(&tab).cloned()
    }

    /// Releases the session of a closed tab.
    pub fn close(&self, tab: u64) {
        if let Some(session) = self.open.borrow_mut().remove(&tab) {
            session.reset();
        }
    }

    pub fn count(&self) -> usize {
        self.open.borrow().len()
    }

    /// Starts one request for `tab`.
    pub fn start(&self, tab: u64, method: Method) -> Result<Request, Error> {
        self.open(tab).start(method)
    }

    /// Matches the answer with `tag` to its request in `tab`'s session.
    pub fn take(&self, tab: u64, tag: &str) -> Option<Method> {
        let session = self.find(tab)?;
        session.take(tag)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devtools::protocol::MAX_REQUESTS_PER_SESSION;

    #[test]
    fn a_request_gets_its_own_number() {
        let session = Session::new(3);
        let first = session.start(Method::DomTree).expect("first");
        let second = session.start(Method::Storage).expect("second");
        assert_eq!(first.id, 1);
        assert_eq!(second.id, 2);
        assert_ne!(first.tag, second.tag);
        assert_eq!(session.pending(), 2);
    }

    #[test]
    fn an_answer_matches_once() {
        let session = Session::new(3);
        let request = session.start(Method::Styles).expect("request");
        assert_eq!(session.take(&request.tag), Some(Method::Styles));
        assert_eq!(session.take(&request.tag), None);
        assert_eq!(session.pending(), 0);
        assert_eq!(session.answered(), 1);
    }

    #[test]
    fn an_answer_for_another_tab_is_dropped() {
        let sessions = Sessions::default();
        let request = sessions.start(3, Method::DomTree).expect("request");
        assert_eq!(sessions.take(4, &request.tag), None);
        assert_eq!(sessions.take(3, &request.tag), Some(Method::DomTree));
    }

    #[test]
    fn an_answer_with_another_method_is_dropped() {
        let session = Session::new(1);
        let request = session.start(Method::DomTree).expect("request");
        let wrong = Method::Storage.tag(1, request.id);
        assert_eq!(session.take(&wrong), None);
    }

    #[test]
    fn the_waiting_table_is_bounded() {
        let session = Session::new(1);
        for _ in 0..MAX_REQUESTS_PER_SESSION {
            session.start(Method::DomTree).expect("inside the limit");
        }
        let refused = session.start(Method::DomTree).expect_err("the limit");
        assert_eq!(refused.code, protocol::TOO_MANY_REQUESTS);
        assert_eq!(session.pending(), MAX_REQUESTS_PER_SESSION);
    }

    #[test]
    fn closing_a_tab_releases_its_session() {
        let sessions = Sessions::default();
        sessions.start(9, Method::DomTree).expect("request");
        assert_eq!(sessions.count(), 1);
        sessions.close(9);
        assert_eq!(sessions.count(), 0);
        assert!(sessions.find(9).is_none());
    }

    #[test]
    fn a_garbage_tag_is_not_an_answer() {
        let sessions = Sessions::default();
        sessions.start(1, Method::DomTree).expect("request");
        for tag in ["", "dom", "fox1.1.1", "fox1.1.1.nope", "fox1.1.99.dom"] {
            assert_eq!(sessions.take(1, tag), None, "{tag:?}");
        }
        assert_eq!(sessions.open(1).pending(), 1);
    }
}
