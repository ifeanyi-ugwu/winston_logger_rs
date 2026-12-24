use crate::{CmpOp, FieldPath, Filter, Test};

/// A store that can evaluate part of a filter itself.
///
/// Every query returned must select exactly the records [`Filter::matches`]
/// accepts for the node it stands for. Return `None` from `test` where the
/// store cannot promise that. A refused [`Test::Between`] is narrowed with the
/// store's two comparisons and checked on the client.
pub trait Backend {
    type Query;

    fn test(&self, path: &FieldPath, test: &Test) -> Option<Self::Query>;
    /// `parts` has at least two queries.
    fn and(&self, parts: Vec<Self::Query>) -> Self::Query;
    /// `parts` has at least two queries.
    fn or(&self, parts: Vec<Self::Query>) -> Self::Query;
    fn not(&self, inner: Self::Query) -> Self::Query;
}

/// A filter split between a store and the client.
///
/// `pushed` selects a superset of the matches, or every record when `None`.
/// Applying `residual` to what it selects leaves exactly the matches. With a
/// residual, skip, limit and projection belong after it, and a record must not
/// be deleted unless it passed.
#[derive(Debug)]
pub struct Plan<Q> {
    pub pushed: Option<Q>,
    pub residual: Option<Filter>,
}

impl Filter {
    pub fn plan<B: Backend>(&self, backend: &B) -> Plan<B::Query> {
        let client_side = || Plan {
            pushed: None,
            residual: Some(self.clone()),
        };
        match self {
            Filter::Field(path, test) => match backend.test(path, test) {
                Some(query) => Plan {
                    pushed: Some(query),
                    residual: None,
                },
                // Both comparisons hold wherever one value lies between the
                // bounds, so they narrow what the store returns.
                None => match test {
                    Test::Between(low, high) => {
                        let bounds = [(CmpOp::Gte, low), (CmpOp::Lte, high)];
                        let narrowed = bounds
                            .into_iter()
                            .filter_map(|(op, bound)| {
                                backend.test(path, &Test::Cmp(op, bound.clone()))
                            })
                            .collect();
                        Plan {
                            pushed: join(narrowed, |parts| backend.and(parts)),
                            residual: Some(self.clone()),
                        }
                    }
                    _ => client_side(),
                },
            },
            Filter::And(parts) => {
                let mut pushed = Vec::new();
                let mut residual = Vec::new();
                for part in parts {
                    let plan = part.plan(backend);
                    pushed.extend(plan.pushed);
                    residual.extend(plan.residual);
                }
                Plan {
                    pushed: join(pushed, |parts| backend.and(parts)),
                    residual: join(residual, Filter::And),
                }
            }
            Filter::Or(parts) => {
                let mut pushed = Vec::new();
                let mut exact = true;
                for part in parts {
                    let plan = part.plan(backend);
                    exact &= plan.residual.is_none();
                    // One unrestricted branch leaves the whole `Or` unrestricted.
                    let Some(query) = plan.pushed else {
                        return client_side();
                    };
                    pushed.push(query);
                }
                match join(pushed, |parts| backend.or(parts)) {
                    Some(query) => Plan {
                        pushed: Some(query),
                        residual: (!exact).then(|| self.clone()),
                    },
                    None => client_side(),
                }
            }
            // The complement of a superset would lose matches.
            Filter::Not(inner) => match inner.plan(backend) {
                Plan {
                    pushed: Some(query),
                    residual: None,
                } => Plan {
                    pushed: Some(backend.not(query)),
                    residual: None,
                },
                _ => client_side(),
            },
        }
    }
}

fn join<T>(mut parts: Vec<T>, combine: impl FnOnce(Vec<T>) -> T) -> Option<T> {
    match parts.len() {
        0 | 1 => parts.pop(),
        _ => Some(combine(parts)),
    }
}
