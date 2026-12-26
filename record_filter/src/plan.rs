use crate::{CmpOp, FieldPath, Filter, Test};

/// A store that can evaluate part of a filter itself.
///
/// Every query returned must select exactly the records [`Filter::matches`]
/// accepts for the node it stands for. Return `None` from `test` where the
/// store cannot promise that. A refused [`Test::Between`] is narrowed with the
/// store's two comparisons and checked on the client.
pub trait Backend {
    /// A fragment of the store's own query, such as a condition that
    /// [`Backend::and`], [`Backend::or`] and [`Backend::not`] can combine.
    type Query;

    /// Translates one field test, or returns `None` if the store cannot decide it
    /// as [`Filter::matches`] does. That covers missing fields, arrays and
    /// mismatched types, described on [`Test`], and the byte order of strings.
    ///
    /// [`Test`] is non-exhaustive, so an implementation in another crate needs a
    /// wildcard arm, where `None` is the safe answer.
    ///
    /// A returned query may be discarded, and one refused [`Test::Between`] leads
    /// to further calls for its two bounds. State that belongs to a query, such as
    /// bound parameters, therefore has to travel inside [`Backend::Query`].
    fn test(&self, path: &FieldPath, test: &Test) -> Option<Self::Query>;
    /// `parts` has at least two queries.
    fn and(&self, parts: Vec<Self::Query>) -> Self::Query;
    /// `parts` has at least two queries.
    fn or(&self, parts: Vec<Self::Query>) -> Self::Query;
    /// Selects every record that `inner` does not, records missing the field
    /// included. In a store with three-valued logic, a plain `NOT` over a
    /// comparison with `NULL` drops those records.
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
    /// The query to run in the store. `None` means the store has to return every
    /// record.
    pub pushed: Option<Q>,
    /// The filter to apply on the client to what the store returned. `None` means
    /// no check is needed.
    pub residual: Option<Filter>,
}

impl Filter {
    /// Splits the filter between `backend` and the client. Nothing is run against
    /// the store or a record.
    ///
    /// Each part of an `And` is planned on its own. An `Or` is pushed only if every
    /// branch pushes a query, and stays whole in the residual if it is not pushed or
    /// any branch has a residual. A `Not` is pushed only if its inner filter is
    /// pushed with no residual, and is otherwise left to the client. A refused
    /// [`Test::Between`] pushes whichever of its bounds the store accepts and stays
    /// in the residual. An empty `Or` is not pushed, although it matches nothing.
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
