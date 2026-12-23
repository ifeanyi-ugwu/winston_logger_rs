//! The records every logger is asked to write.

/// Distinct records before the pool repeats. `seq` keeps counting.
const POOL_SIZE: usize = 1024;

pub struct Event<'a> {
    pub seq: u64,
    pub message: &'a str,
    pub user: &'a str,
    pub path: &'a str,
    pub status: u64,
    pub elapsed_ms: f64,
}

struct Template {
    message: String,
    user: String,
    path: String,
    status: u64,
    elapsed_ms: f64,
}

/// Built from a fixed seed, so every process and every run logs the same data.
pub struct Pool(Vec<Template>);

impl Pool {
    pub fn new() -> Self {
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let templates = (0..POOL_SIZE)
            .map(|i| {
                // One record in 16 carries characters a JSON encoder must handle.
                let awkward = if i % 16 == 0 {
                    " \"quoted\" back\\slash\nnewline ünïcode"
                } else {
                    ""
                };
                Template {
                    message: format!(
                        "request completed{}{awkward}",
                        ".".repeat(next() as usize % 40)
                    ),
                    user: format!("user-{}", next() % 100_000),
                    path: format!("/api/v1/{}", "segment/".repeat(1 + next() as usize % 5)),
                    status: [200, 201, 204, 400, 404, 500][next() as usize % 6],
                    // Eighths are exact in binary, so every encoder round-trips them.
                    elapsed_ms: (next() % 80_000) as f64 / 8.0,
                }
            })
            .collect();
        Self(templates)
    }

    pub fn event(&self, seq: u64) -> Event<'_> {
        let template = &self.0[seq as usize % POOL_SIZE];
        Event {
            seq,
            message: &template.message,
            user: &template.user,
            path: &template.path,
            status: template.status,
            elapsed_ms: template.elapsed_ms,
        }
    }
}
