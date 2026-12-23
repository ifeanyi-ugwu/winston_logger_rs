use logform::FormattedEntry;
use winston::{LoggerTransport, OverflowPolicy};
use winston_transport::{Medium, Transport, TransportResult};

struct Local;
struct Remote;

impl Transport for Local {
    const MEDIUM: Medium = Medium::Local;
    async fn log(&mut self, _: FormattedEntry) -> TransportResult<()> {
        Ok(())
    }
}

impl Transport for Remote {
    const MEDIUM: Medium = Medium::Remote;
    async fn log(&mut self, _: FormattedEntry) -> TransportResult<()> {
        Ok(())
    }
}

#[test]
fn medium_selects_the_default_overflow_policy() {
    assert_eq!(
        LoggerTransport::new(Local).overflow_policy(),
        OverflowPolicy::Block
    );
    assert_eq!(
        LoggerTransport::new(Remote).overflow_policy(),
        OverflowPolicy::DropNewest
    );
}

#[test]
fn explicit_policy_overrides_the_medium_default() {
    let t = LoggerTransport::new(Remote).with_overflow_policy(OverflowPolicy::Block);
    assert_eq!(t.overflow_policy(), OverflowPolicy::Block);
}
