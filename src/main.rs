mod lifecycle;

use lifecycle::Lifecycle;

fn main() {
    let mut lifecycle = Lifecycle::Disabled;
    lifecycle
        .transition(Lifecycle::Active)
        .expect("bootstrap lifecycle transition must be valid");

    println!("Hyprrust bootstrap ({lifecycle:?})");
}
