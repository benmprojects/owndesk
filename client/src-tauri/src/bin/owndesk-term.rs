//! `owndesk-term`: see and control an OwnDesk host from a terminal. It lives
//! in the app's library (`term`), sharing its saved PCs, key and connections.

fn main() {
    owndesk_client_lib::term::main()
}
