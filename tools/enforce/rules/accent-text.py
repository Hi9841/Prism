MESSAGE = (
    "Use `accent_text` for text and icons. `accent` is a fill: as text it is about 3:1 on the light theme, "
    "and pins, links and hints were hard to read there."
)
BAD = [
    {"crates/prism-ui/src/a.rs": 'fn f(t: &Theme) { row.child(icon("plus", 14., t.accent)); }'},
    {"crates/prism-ui/src/a.rs": 'fn f(t: &Theme) { row.child(icon(glyph, 14., if active { t.accent } else { t.fg })); }'},
    {"crates/prism-ui/src/a.rs": "fn f(t: &Theme) { div().text_color(hsla(t.accent)).child(label); }"},
    {"crates/prism-ui/src/a.rs": "fn f(t: &Theme) { transition::hover_paint(&key, (t.accent, t.fg), (t.surface, t.surface), Timing::PRESS, window, cx); }"},
]
GOOD = [
    {"crates/prism-ui/src/a.rs": 'fn f(t: &Theme) { row.child(icon("plus", 14., t.accent_text)); }'},
    {"crates/prism-ui/src/a.rs": "fn f(t: &Theme) { div().bg(hsla(t.accent)).text_color(hsla(t.accent_fg)).child(label); }"},
    {"crates/prism-ui/src/a.rs": "fn f(t: &Theme) { div().border_color(hsla(fade(t.accent, 46.0))).child(icon(name, 14., t.fg)); }"},
    {"crates/prism-ui/src/a.rs": "fn f(t: &Theme) { transition::hover_paint(&key, (t.fg, t.fg), (t.accent, t.accent), Timing::PRESS, window, cx); }"},
]

ICONS = {"icon", "icon_stroke", "spinning_icon"}


def text_colors(call):
    """The arguments of `call` that color text or an icon."""
    function, arguments = call.field("function"), call.field("arguments")
    if function is None or arguments is None:
        return []
    values = [child for child in arguments.children() if child.is_named()]
    name = function.text().split("::")[-1]
    if name in ICONS:
        return values
    if function.kind() == "field_expression" and function.field("field").text() == "text_color":
        return values
    # hover_paint(id, (text, hovered text), (fill, hovered fill), ...)
    return values[1:2] if name == "hover_paint" else []


def check(repo):
    for path in repo.files("crates/prism-ui/src/**", language="rust"):
        for call in repo.tree(path).find_all(kind="call_expression"):
            for value in text_colors(call):
                found = [value] if value.kind() == "field_expression" else []
                found += value.find_all(kind="field_expression")
                for use in found:
                    if use.field("field").text() == "accent":
                        yield path, use
