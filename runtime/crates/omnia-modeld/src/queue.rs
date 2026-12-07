//! Who uses the model next.
//!
//! There is one model and one slot: llama.cpp runs a single request at a time
//! here (see `plan::argv`, `--parallel 1`), so every request waits for the
//! one before it. This decides the order. The rules:
//!
//! 1. **A person first.** Anything not run by an agent is someone waiting at
//!    a prompt. People are served in the order they asked.
//! 2. **Agents take turns.** Among agents, the one served least recently
//!    goes next, so a busy agent cannot starve a quiet one. Each agent's own
//!    requests stay in order.
//! 3. **A person interrupts an agent.** When someone asks while an agent's
//!    request is generating, and that request can be resumed, the agent is
//!    told to stop at the next token. Its request goes back to the front of
//!    its own queue, with what it had generated so far, and continues when
//!    the person is done (`front.rs` does the resuming).
//!
//! Nothing here does I/O. It is a state machine behind a mutex.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Class {
    Person,
    Agent(String),
}

impl Class {
    pub fn label(&self) -> String {
        match self {
            Class::Person => "person".into(),
            Class::Agent(name) => format!("agent {name}"),
        }
    }
}

#[derive(Debug, Clone)]
struct Ticket {
    class: Class,
    /// Can be stopped and resumed. Only agents' plain-text requests: a
    /// grammar-constrained one cannot pick up in the middle of its grammar.
    preemptible: bool,
}

#[derive(Debug)]
pub struct Running {
    pub id: u64,
    pub class: Class,
    pub preemptible: bool,
    pub since: Instant,
    /// Set when a person is waiting; read by the request between tokens.
    pub preempt: Arc<AtomicBool>,
}

#[derive(Debug, Default)]
pub struct State {
    next_id: u64,
    tickets: HashMap<u64, Ticket>,
    people: VecDeque<u64>,
    agents: BTreeMap<String, VecDeque<u64>>,
    /// When each agent last got the slot, by turn number.
    served_at: HashMap<String, u64>,
    turn: u64,
    running: Option<Running>,
    pub preemptions: u64,
}

impl State {
    /// Queue a request and return its ticket.
    pub fn enqueue(&mut self, class: Class, preemptible: bool) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.tickets.insert(
            id,
            Ticket {
                class: class.clone(),
                preemptible: preemptible && class != Class::Person,
            },
        );
        self.push(id, &class, false);
        if class == Class::Person {
            self.ask_running_agent_to_yield();
        }
        self.dispatch();
        id
    }

    fn push(&mut self, id: u64, class: &Class, front: bool) {
        let queue = match class {
            Class::Person => &mut self.people,
            Class::Agent(name) => self.agents.entry(name.clone()).or_default(),
        };
        if front {
            queue.push_front(id);
        } else {
            queue.push_back(id);
        }
    }

    fn ask_running_agent_to_yield(&mut self) {
        if let Some(running) = &self.running {
            if running.preemptible && !running.preempt.load(Ordering::SeqCst) {
                running.preempt.store(true, Ordering::SeqCst);
            }
        }
    }

    /// Give the slot to whoever is next, if it is free.
    fn dispatch(&mut self) {
        if self.running.is_some() {
            return;
        }
        let Some(id) = self.pick() else {
            return;
        };
        let Some(ticket) = self.tickets.get(&id) else {
            return;
        };
        self.turn += 1;
        if let Class::Agent(name) = &ticket.class {
            self.served_at.insert(name.clone(), self.turn);
        }
        self.running = Some(Running {
            id,
            class: ticket.class.clone(),
            preemptible: ticket.preemptible,
            since: Instant::now(),
            preempt: Arc::new(AtomicBool::new(false)),
        });
        // A person may already be waiting behind a request that has only
        // just been granted: tell it straight away.
        if !self.people.is_empty() {
            self.ask_running_agent_to_yield();
        }
    }

    fn pick(&mut self) -> Option<u64> {
        if let Some(id) = self.people.pop_front() {
            return Some(id);
        }
        let name = self
            .agents
            .iter()
            .filter(|(_, queue)| !queue.is_empty())
            .min_by_key(|(name, _)| (self.served_at.get(*name).copied().unwrap_or(0), *name))
            .map(|(name, _)| name.clone())?;
        let queue = self.agents.get_mut(&name)?;
        let id = queue.pop_front();
        if queue.is_empty() {
            self.agents.remove(&name);
        }
        id
    }

    /// The running request's stop flag, if `id` holds the slot.
    pub fn granted(&self, id: u64) -> Option<Arc<AtomicBool>> {
        self.running
            .as_ref()
            .filter(|running| running.id == id)
            .map(|running| Arc::clone(&running.preempt))
    }

    /// The request is done, or gone: free the slot.
    pub fn finish(&mut self, id: u64) {
        if self.running.as_ref().is_some_and(|r| r.id == id) {
            self.running = None;
        }
        self.remove_waiting(id);
        self.tickets.remove(&id);
        self.dispatch();
    }

    /// The running request stopped for a person: back to the front of its
    /// own queue, keeping its ticket.
    pub fn yield_slot(&mut self, id: u64) {
        if !self.running.as_ref().is_some_and(|r| r.id == id) {
            return;
        }
        let Some(running) = self.running.take() else {
            return;
        };
        self.preemptions += 1;
        self.push(id, &running.class, true);
        self.dispatch();
    }

    fn remove_waiting(&mut self, id: u64) {
        self.people.retain(|t| *t != id);
        self.agents.retain(|_, queue| {
            queue.retain(|t| *t != id);
            !queue.is_empty()
        });
    }

    pub fn running(&self) -> Option<&Running> {
        self.running.as_ref()
    }

    /// How many are waiting, people and each agent.
    pub fn waiting(&self) -> (usize, BTreeMap<String, usize>) {
        (
            self.people.len(),
            self.agents
                .iter()
                .map(|(name, queue)| (name.clone(), queue.len()))
                .collect(),
        )
    }
}

/// The state behind a lock, and a way to wait for a turn.
#[derive(Default)]
pub struct Scheduler {
    pub state: Mutex<State>,
    turn: Condvar,
}

impl Scheduler {
    pub fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn enqueue(&self, class: Class, preemptible: bool) -> u64 {
        let id = self.lock().enqueue(class, preemptible);
        self.turn.notify_all();
        id
    }

    /// Wait until `id` holds the slot. `gone` is asked every half second;
    /// when the caller has hung up, the ticket is dropped and this returns
    /// `None`.
    pub fn wait(&self, id: u64, gone: &dyn Fn() -> bool) -> Option<Arc<AtomicBool>> {
        let mut state = self.lock();
        loop {
            if let Some(flag) = state.granted(id) {
                return Some(flag);
            }
            if gone() {
                state.finish(id);
                drop(state);
                self.turn.notify_all();
                return None;
            }
            state = self
                .turn
                .wait_timeout(state, Duration::from_millis(500))
                .map(|(state, _)| state)
                .unwrap_or_else(|p| p.into_inner().0);
        }
    }

    pub fn finish(&self, id: u64) {
        self.lock().finish(id);
        self.turn.notify_all();
    }

    pub fn yield_slot(&self, id: u64) {
        self.lock().yield_slot(id);
        self.turn.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(name: &str) -> Class {
        Class::Agent(name.into())
    }

    fn running(state: &State) -> Option<u64> {
        state.running().map(|r| r.id)
    }

    #[test]
    fn the_first_request_runs_at_once() {
        let mut state = State::default();
        let id = state.enqueue(agent("a"), true);
        assert_eq!(running(&state), Some(id));
        assert!(state.granted(id).is_some());
    }

    #[test]
    fn a_person_goes_before_every_waiting_agent() {
        let mut state = State::default();
        let first = state.enqueue(agent("a"), false);
        let _a2 = state.enqueue(agent("a"), false);
        let _b = state.enqueue(agent("b"), false);
        let person = state.enqueue(Class::Person, false);
        state.finish(first);
        assert_eq!(running(&state), Some(person));
    }

    #[test]
    fn agents_take_turns() {
        let mut state = State::default();
        let a1 = state.enqueue(agent("a"), false);
        let a2 = state.enqueue(agent("a"), false);
        let a3 = state.enqueue(agent("a"), false);
        let b1 = state.enqueue(agent("b"), false);
        let c1 = state.enqueue(agent("c"), false);
        let mut order = vec![];
        for _ in 0..5 {
            let id = running(&state).unwrap();
            order.push(id);
            state.finish(id);
        }
        // a was just served; b and c have never been, then a again.
        assert_eq!(order, vec![a1, b1, c1, a2, a3]);
    }

    #[test]
    fn a_person_asks_a_resumable_agent_to_yield_and_it_resumes_first() {
        let mut state = State::default();
        let a = state.enqueue(agent("a"), true);
        let b = state.enqueue(agent("b"), true);
        let flag = state.granted(a).unwrap();
        assert!(!flag.load(Ordering::SeqCst));
        let person = state.enqueue(Class::Person, false);
        assert!(
            flag.load(Ordering::SeqCst),
            "the agent was not asked to yield"
        );

        state.yield_slot(a);
        assert_eq!(state.preemptions, 1);
        assert_eq!(running(&state), Some(person));
        state.finish(person);
        // Turns still apply after the person: b has not been served at all,
        // a has, so b goes first and a resumes after it.
        assert_eq!(running(&state), Some(b));
        state.finish(b);
        assert_eq!(running(&state), Some(a));
        state.finish(a);
        assert!(running(&state).is_none());
    }

    #[test]
    fn a_yielded_request_is_first_in_its_own_queue() {
        let mut state = State::default();
        let a1 = state.enqueue(agent("a"), true);
        let a2 = state.enqueue(agent("a"), true);
        let person = state.enqueue(Class::Person, false);
        state.yield_slot(a1);
        assert_eq!(running(&state), Some(person));
        state.finish(person);
        assert_eq!(running(&state), Some(a1));
        state.finish(a1);
        assert_eq!(running(&state), Some(a2));
    }

    #[test]
    fn an_atomic_request_is_not_asked_to_yield() {
        let mut state = State::default();
        let a = state.enqueue(agent("a"), false);
        let flag = state.granted(a).unwrap();
        state.enqueue(Class::Person, false);
        assert!(!flag.load(Ordering::SeqCst));
    }

    #[test]
    fn a_person_is_never_preemptible() {
        let mut state = State::default();
        let person = state.enqueue(Class::Person, true);
        let flag = state.granted(person).unwrap();
        state.enqueue(Class::Person, false);
        assert!(!flag.load(Ordering::SeqCst));
    }

    #[test]
    fn a_caller_that_hangs_up_leaves_the_queue() {
        let mut state = State::default();
        let a = state.enqueue(agent("a"), false);
        let b = state.enqueue(agent("b"), false);
        state.finish(b); // gone while waiting
        assert_eq!(state.waiting().1.get("b"), None);
        state.finish(a);
        assert!(running(&state).is_none());
    }

    #[test]
    fn waiting_threads_are_woken_in_turn() {
        let scheduler = Arc::new(Scheduler::default());
        let first = scheduler.enqueue(agent("a"), false);
        let second = scheduler.enqueue(Class::Person, false);
        let waiter = {
            let scheduler = Arc::clone(&scheduler);
            std::thread::spawn(move || scheduler.wait(second, &|| false).is_some())
        };
        std::thread::sleep(Duration::from_millis(50));
        scheduler.finish(first);
        assert!(waiter.join().unwrap());
        assert_eq!(scheduler.lock().running().map(|r| r.id), Some(second));
    }

    #[test]
    fn a_waiter_that_is_gone_gives_up_its_ticket() {
        let scheduler = Scheduler::default();
        let _first = scheduler.enqueue(agent("a"), false);
        let second = scheduler.enqueue(agent("b"), false);
        assert!(scheduler.wait(second, &|| true).is_none());
        assert_eq!(scheduler.lock().waiting().1.get("b"), None);
    }
}
