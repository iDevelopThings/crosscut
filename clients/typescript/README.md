# Direct TypeScript client

This is the owner of the Windows named-pipe client for application code, including agent coordinators. Milestone 2 introduces the package when the first real request is available. It will register actual checkout roots, return workspace and attachment handles, pass the explicit workspace on scoped calls and release its own attachment.

Use [the protocol crate](../../crates/protocol/src/lib.rs) as the wire-contract owner. Test the same serialized requests and errors through both clients and the real daemon. Keep checkout discovery policy, index state and language-server process ownership in the service.
