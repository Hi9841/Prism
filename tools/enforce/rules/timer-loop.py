MESSAGE = (
    "End this loop when no frame shows its work (see `painted` in text_input.rs), or say with an `enforce-ignore` "
    "why it may run while Prism is hidden. Prism is hidden for weeks: a caret blink that only its render ended "
    "woke it twice a second all that time."
)
BAD = [
    {
        "crates/prism-ui/src/a.rs": "fn f() { cx.spawn(async move |this, cx| { loop { Timer::after(Duration::from_millis(500)).await; "
        "if this.update(cx, |this, cx| { this.on = !this.on; cx.notify(); }).is_err() { return; } } }); }"
    },
    {"crates/prism-ui/src/a.rs": "fn f() { cx.spawn(async move |_, cx| loop { Timer::after(DELAY).await; tick(cx); }); }"},
    {"crates/prism-app/src/a.rs": "fn f() { cx.spawn(async move |cx| { while running() { Timer::after(DELAY).await; tick(cx); } }); }"},
]
GOOD = [
    {
        "crates/prism-ui/src/a.rs": "fn f() { cx.spawn(async move |this, cx| { loop { Timer::after(Duration::from_millis(500)).await; "
        "let goes_on = this.update(cx, |this, cx| { if !std::mem::take(&mut this.painted) { return false; } cx.notify(); true }); "
        "if !matches!(goes_on, Ok(true)) { return; } } }); }"
    },
    {"crates/prism-ui/src/a.rs": "fn f() { cx.spawn(async move |this, cx| { Timer::after(DELAY).await; this.update(cx, done) }); }"},
    {"crates/prism-ui/src/a.rs": "fn f() { for ms in DELAYS { Timer::after(Duration::from_millis(*ms)).await; } }"},
]

# What tells a loop that the user can see its work.
SEEN = {"painted", "is_window_visible", "palette_held_open"}


def check(repo):
    for path in repo.files("crates/prism-*/src/**", language="rust"):
        root = repo.tree(path)
        for kind in ("loop_expression", "while_expression"):
            for loop in root.find_all(kind=kind):
                waits = loop.find(pattern="Timer::after($DELAY)")
                names = {name.text() for part in ("identifier", "field_identifier") for name in loop.find_all(kind=part)}
                if waits and not names & SEEN:
                    yield path, loop
