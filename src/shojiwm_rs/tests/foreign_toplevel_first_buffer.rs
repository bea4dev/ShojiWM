//! A toplevel is announced on the foreign-toplevel protocols with its first
//! buffer, not when its role is made.

mod common;

use smithay::wayland::foreign_toplevel_list::ForeignToplevelHandle;

fn setup() {}

fn identifiers(session: &common::Session) -> Vec<Option<String>> {
    session
        .state
        .space
        .elements()
        .map(|window| {
            window
                .user_data()
                .get::<ForeignToplevelHandle>()
                .map(|handle| handle.identifier())
        })
        .collect()
}

#[test]
fn a_toplevel_is_announced_with_its_first_buffer() {
    let mut session = common::Session::new(setup);
    let surface = session.map_toplevel();
    assert_eq!(
        identifiers(&session),
        vec![None],
        "announced before any buffer"
    );

    session.attach_buffer(&surface, 100, 100);
    let first = identifiers(&session);
    assert!(first[0].is_some(), "not announced with its first buffer");

    session.attach_buffer(&surface, 100, 100);
    assert_eq!(identifiers(&session), first, "announced again");
}
