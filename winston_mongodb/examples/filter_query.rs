//! What MongoDB is asked to run for a filtered query, and what is left for the
//! client to check.
//!
//! `cargo run -p winston_mongodb --example filter_query`

use winston_mongodb::MongoBackend;
use winston_transport::{
    record_filter::{field, Pattern},
    LogQuery,
};

fn main() {
    let query = LogQuery::new()
        .levels(vec!["warn", "error"])
        .filter(field("user.age").between(18, 65) & field("status").ne("suspended"));
    show("levels, a range and a negation", &query);

    let pattern = Pattern::new(r"timed out after \d+ms").expect("valid pattern");
    let query = LogQuery::new().filter(field("message").regex(pattern));
    show("a regular expression", &query);
}

fn show(title: &str, query: &LogQuery) {
    let plan = query.predicate().plan(&MongoBackend);
    println!("{title}");
    println!("  MongoDB runs:  {:?}", plan.pushed);
    println!("  client checks: {:?}\n", plan.residual);
}
