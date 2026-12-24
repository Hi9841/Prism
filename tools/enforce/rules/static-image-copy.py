MESSAGE = (
    "Ask the control with `STM_GETIMAGE` which bitmap it kept, and delete yours when it is another one. A static "
    "control shows its own copy of a bitmap with alpha: the Start icon leaked one bitmap into Explorer at each refresh."
)
BAD = [
    {"a.rs": "fn show() { SendMessageW(window, STM_SETIMAGE, IMAGE_BITMAP, bitmap as isize); ICON.set(bitmap); }"},
    {"a.rs": "fn show() { let old = SendMessageW(window, STM_GETIMAGE, 0, 0); SendMessageW(window, STM_SETIMAGE, 0, bitmap as isize); }"},
]
GOOD = [
    {
        "a.rs": "fn show() { SendMessageW(window, STM_SETIMAGE, IMAGE_BITMAP, bitmap as isize);"
        " if SendMessageW(window, STM_GETIMAGE, IMAGE_BITMAP, 0) as Hbitmap != bitmap { DeleteObject(bitmap); } }"
    },
    {"a.rs": "fn clear() { let old = SendMessageW(window, STM_SETIMAGE, IMAGE_BITMAP, 0); DeleteObject(old); }"},
]


def check(repo):
    for path in repo.files(language="rust"):
        for function in repo.tree(path).find_all(kind="function_item"):
            calls = []
            for call in function.find_all(kind="call_expression"):
                values = [child.text() for child in call.field("arguments").children() if child.is_named()]
                calls.append((call, values))
            for at, (call, values) in enumerate(calls):
                if "STM_SETIMAGE" not in values or values[-1] == "0":
                    continue
                if not any("STM_GETIMAGE" in later for _, later in calls[at + 1 :]):
                    yield path, call
