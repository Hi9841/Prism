import re

MESSAGE = (
    "Write this trait by hand and compare the value that the enum derefs to. A derive also compares the variant: "
    "a constant and an equal text made at run time were two different `SharedString`s, and a map lookup by `&str` "
    "found no app row and no pin."
)
VALUE = "impl<T: ?Sized> Deref for Text<'_, T> { type Target = T; fn deref(&self) -> &T { todo!() } }"
BAD = [
    {"a.rs": "#[derive(Eq, PartialEq, Hash)] pub enum Text<'a, T: ?Sized> { Borrowed(&'a T), Owned(Arc<T>) }\n" + VALUE},
    {"a.rs": "#[derive(Clone, PartialOrd)] /// A text.\npub enum Text<'a, T: ?Sized> { Borrowed(&'a T), Owned(Arc<T>) }\n" + VALUE},
    {"a.rs": "#[derive(Hash)] enum Id { Static(&'static str), Made(String) }\nimpl std::borrow::Borrow<str> for Id { fn borrow(&self) -> &str { todo!() } }"},
]
GOOD = [
    {"a.rs": "#[derive(Clone)] pub enum Text<'a, T: ?Sized> { Borrowed(&'a T), Owned(Arc<T>) }\n" + VALUE},
    {"a.rs": "#[derive(PartialEq, Hash)] enum Key { Up, Down }"},
    {"a.rs": "#[derive(PartialEq, Hash)] struct Name(String);\nimpl Deref for Name { type Target = str; fn deref(&self) -> &str { &self.0 } }"},
]

COMPARES = re.compile(r"\b(PartialEq|Eq|PartialOrd|Ord|Hash)\b")


def check(repo):
    for path in repo.files(language="rust"):
        root = repo.tree(path)
        stands_for_value = set()
        for item in root.find_all(kind="impl_item"):
            trait, target = item.field("trait"), item.field("type")
            if trait and target and re.search(r"\b(Deref|Borrow<.*>)$", trait.text()):
                stands_for_value.add(target.text().split("<")[0])
        for enum in root.find_all(kind="enum_item"):
            if enum.field("name").text() not in stands_for_value:
                continue
            before = enum.prev()
            while before is not None and before.kind() in ("attribute_item", "line_comment", "block_comment"):
                if before.kind() == "attribute_item" and "derive" in before.text() and COMPARES.search(before.text()):
                    yield path, before
                before = before.prev()
