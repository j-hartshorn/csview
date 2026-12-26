//! The key map as shown in popups and `--help`. The bindings themselves are in `app.rs`.

pub struct Section {
    pub title: &'static str,
    pub keys: &'static [(&'static str, &'static str)],
}

pub const GOTO: Section = Section {
    title: "Go to",
    keys: &[
        ("gg", "first row (10gg: row 10)"),
        ("ge", "last row"),
        ("gh", "first column"),
        ("gl", "last column"),
    ],
};

pub const NEXT_BLANK: Section = Section {
    title: "Next blank cell",
    keys: &[("]j ]k", "down, up"), ("]l ]h", "right, left")],
};

pub const NEXT_FILLED: Section = Section {
    title: "Next non-blank cell",
    keys: &[("[j [k", "down, up"), ("[l [h", "right, left")],
};

pub const COMMANDS: Section = Section {
    title: "Commands",
    keys: &[
        (":w [path]", "save (:w! to force)"),
        (":q", "close (:q! to discard)"),
        (":wq", "save and close"),
        (":123", "go to row 123"),
        (":header", "toggle header row"),
        (":s/a/b/", "replace in selection"),
        (":sql [query]", "editor, or run directly"),
    ],
};

pub const ALL: &[Section] = &[
    Section {
        title: "Move",
        keys: &[
            ("h j k l", "or arrows (10j: 10 down)"),
            ("^d ^u", "half page down, up"),
            ("^f ^b", "page down, up"),
        ],
    },
    GOTO,
    Section {
        title: "Select",
        keys: &[
            ("v", "extend with motions"),
            ("x X", "row, column (or extend)"),
            ("%", "everything"),
            (";", "only the cursor"),
        ],
    },
    Section {
        title: "Search",
        keys: &[
            ("/", "find by regex"),
            ("n N", "next, previous match"),
            ("] h j k l", "to blank cell"),
            ("[ h j k l", "to non-blank cell"),
        ],
    },
    Section {
        title: "Edit",
        keys: &[
            ("i a", "edit at start, end"),
            ("c", "replace cell"),
            ("esc enter", "keep edit"),
            ("tab", "keep, edit next cell"),
            ("o O", "new row below, above"),
            ("X then o O", "new column right, left"),
            ("y", "copy as CSV"),
            ("d", "delete, and copy"),
            ("p P", "paste after, before"),
            ("x X then p", "paste as new rows, columns"),
            ("u U", "undo, redo"),
        ],
    },
    COMMANDS,
];

pub fn help_text() -> String {
    use std::fmt::Write;
    let mut text = String::with_capacity(1024);
    text.push_str("Keys (^ is ctrl, press ? in csview to see these):\n");
    for section in ALL {
        let _ = write!(text, "\n  {}\n", section.title);
        for (keys, action) in section.keys {
            let _ = writeln!(text, "    {keys:<12}{action}");
        }
    }
    text
}
