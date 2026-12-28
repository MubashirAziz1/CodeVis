//! Turns extracted control flow into the IR's steps, once it is known which calls are
//! kept and which exceptions a `try` catches.
//!
//! The IR has no `try`. What Python writes as `try: f() / except E: g()` is what Rust
//! writes as `match f() { Ok(_) => .., Err(E) => g() }`: the calls, then a branch on
//! how they came out.

use codeviz_ir::{Arm, CallKey, DagNode, ExitKind, Step};

use crate::extract::RawStep;

pub(crate) struct Flow<'a> {
    /// Each call's key; `None` for one that turned out not to be a call.
    pub(crate) keys: &'a [Option<CallKey>],
    /// Whether each `raise` is caught in the function itself.
    pub(crate) caught: &'a [bool],
}

/// What the arm of a `try` that raised nothing is called.
const NOTHING_RAISED: &str = "no exception";

impl Flow<'_> {
    pub(crate) fn steps(&self, raw: &[RawStep]) -> Vec<Step> {
        let mut steps = Vec::new();
        for step in raw {
            if matches!(steps.last(), Some(Step::Exit { .. })) {
                // Anything after an exit in the same block is unreachable.
                break;
            }
            match step {
                RawStep::Call(at) => {
                    if let Some(call) = self.keys.get(*at).cloned().flatten() {
                        steps.push(Step::Call { call });
                    }
                }
                RawStep::Branch { guard, arms } => steps.push(Step::Branch {
                    guard: guard.clone(),
                    arms: arms
                        .iter()
                        .map(|(label, body)| arm(label, self.steps(body)))
                        .collect(),
                }),
                RawStep::Loop { label, body } => steps.push(Step::Loop {
                    label: Some(label.clone()),
                    body: self.steps(body),
                }),
                RawStep::Together(each) => steps.push(Step::Dag {
                    nodes: each
                        .iter()
                        .enumerate()
                        .map(|(at, body)| DagNode {
                            id: at.to_string(),
                            after: Vec::new(),
                            body: self.steps(body),
                        })
                        .collect(),
                }),
                RawStep::Try {
                    body,
                    handlers,
                    otherwise,
                    finally,
                } => self.attempt(body, handlers, otherwise, finally, &mut steps),
                RawStep::Exit {
                    kind,
                    label,
                    raises,
                } => {
                    let caught = raises.and_then(|at| self.caught.get(at).copied());
                    if caught != Some(true) {
                        steps.push(Step::Exit {
                            kind: *kind,
                            label: label.clone(),
                        });
                    }
                }
            }
        }
        steps
    }

    fn attempt(
        &self,
        body: &[RawStep],
        handlers: &[(String, Vec<RawStep>)],
        otherwise: &[RawStep],
        finally: &[RawStep],
        steps: &mut Vec<Step>,
    ) {
        let mut body = self.steps(body);
        let mut finally = self.steps(finally);
        if handlers.is_empty() {
            // `finally` runs before the function ends, though written after.
            let end = if finally.is_empty() || !matches!(body.last(), Some(Step::Exit { .. })) {
                None
            } else {
                body.pop()
            };
            let ended = body.last().is_some_and(leaves);
            steps.append(&mut body);
            if !ended {
                steps.append(&mut finally);
                if !matches!(steps.last(), Some(Step::Exit { .. })) {
                    steps.extend(end);
                }
            }
            return;
        }
        // Where the body ends the function, it does so only when nothing was raised.
        let mut fine = if body.last().is_some_and(leaves) {
            body.pop().into_iter().collect()
        } else {
            self.steps(otherwise)
        };
        let mut arms = vec![arm(NOTHING_RAISED, Vec::new())];
        arms.extend(
            handlers
                .iter()
                .map(|(label, body)| arm(label, self.steps(body))),
        );
        if let Some(first) = arms.first_mut() {
            first.body.append(&mut fine);
        }
        // With every way through returning, `finally` still runs before it does.
        let every_way_ends = arms.iter().all(|a| a.body.last().is_some_and(leaves));
        let mut returns = false;
        if !finally.is_empty() && every_way_ends {
            for arm in &mut arms {
                if matches!(
                    arm.body.last(),
                    Some(Step::Exit {
                        kind: ExitKind::Return,
                        ..
                    })
                ) {
                    arm.body.pop();
                    returns = true;
                }
            }
        }
        steps.append(&mut body);
        steps.push(Step::Branch {
            guard: Some("try".to_owned()),
            arms,
        });
        if !every_way_ends || returns {
            steps.append(&mut finally);
        }
        if returns && !matches!(steps.last(), Some(Step::Exit { .. })) {
            steps.push(Step::Exit {
                kind: ExitKind::Return,
                label: None,
            });
        }
    }
}

/// Whether a step ends the function whatever way it goes.
fn leaves(step: &Step) -> bool {
    match step {
        Step::Exit { .. } => true,
        Step::Branch { arms, .. } => arms.iter().all(|a| a.body.last().is_some_and(leaves)),
        _ => false,
    }
}

fn arm(label: &str, body: Vec<Step>) -> Arm {
    Arm {
        label: label.to_owned(),
        body,
    }
}

/// The keys of the calls that `steps` make.
pub(crate) fn called<'s>(steps: &'s [Step], out: &mut std::collections::HashSet<&'s CallKey>) {
    for step in steps {
        match step {
            Step::Call { call } => {
                out.insert(call);
            }
            Step::Branch { arms, .. } => arms.iter().for_each(|a| called(&a.body, out)),
            Step::Loop { body, .. } => called(body, out),
            Step::Dag { nodes } => nodes.iter().for_each(|n| called(&n.body, out)),
            _ => {}
        }
    }
}
