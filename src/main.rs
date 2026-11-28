mod lifecycle;
mod resources;

use lifecycle::Lifecycle;
use resources::ResourceScope;

fn main() {
    let mut lifecycle = Lifecycle::Disabled;
    lifecycle
        .transition(Lifecycle::Active)
        .expect("bootstrap lifecycle transition must be valid");

    let mut resources = ResourceScope::new();
    let cancellation = resources.token();

    println!("Hyprrust bootstrap ({lifecycle:?})");

    resources.shutdown();
    debug_assert!(cancellation.is_cancelled());
}
