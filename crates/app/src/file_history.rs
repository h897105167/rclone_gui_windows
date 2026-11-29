use std::collections::VecDeque;

const LIMIT: usize = 64;

#[derive(Clone, Copy, Debug)]
pub(crate) enum Step {
    New,
    Back,
    Forward,
}

#[derive(Default)]
pub(crate) struct History {
    scope: Option<(u64, String)>,
    back: VecDeque<String>,
    forward: VecDeque<String>,
}

impl History {
    pub(crate) fn scope(&mut self, epoch: u64, remote: &str) {
        if !matches!(&self.scope, Some((e, r)) if *e == epoch && r == remote) {
            self.scope = Some((epoch, remote.to_owned()));
            self.back.clear();
            self.forward.clear();
        }
    }

    pub(crate) fn target(&self, step: Step) -> Option<&str> {
        match step {
            Step::New => None,
            Step::Back => self.back.back().map(String::as_str),
            Step::Forward => self.forward.back().map(String::as_str),
        }
    }

    /// Advance history only after the target listing has succeeded.
    pub(crate) fn commit(&mut self, step: Step, from: &str, to: &str) {
        if from == to {
            return;
        }
        let stack = match step {
            Step::New => {
                self.forward.clear();
                &mut self.back
            }
            Step::Back => {
                self.back.pop_back();
                &mut self.forward
            }
            Step::Forward => {
                self.forward.pop_back();
                &mut self.back
            }
        };
        if stack.len() == LIMIT {
            stack.pop_front();
        }
        stack.push_back(from.into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_listing_does_not_pop_history_and_new_path_discards_forward() {
        let mut h = History::default();
        h.scope(1, "fixture");
        h.commit(Step::New, "", "a");
        h.commit(Step::New, "a", "a/b");
        assert_eq!(h.target(Step::Back), Some("a"));
        assert_eq!(h.target(Step::Back), Some("a"));
        h.commit(Step::Back, "a/b", "a");
        assert_eq!(h.target(Step::Forward), Some("a/b"));
        h.commit(Step::New, "a", "other");
        assert_eq!(h.target(Step::Forward), None);
        h.scope(2, "fixture");
        assert_eq!(h.target(Step::Back), None);
    }
}
