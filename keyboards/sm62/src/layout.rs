// SM62 physical layout: 62 keys, global rows 0..=9, cols 0..=6.
// Index N = KKEY[N] with the row/col pair in the same order as
// `keyboard.toml`'s layout section.

pub const LAYOUT: [(u8, u8); 62] = [
    (0, 5),
    (0, 4),
    (0, 3),
    (0, 2),
    (0, 1),
    (0, 0),
    (0, 6),
    (1, 5),
    (1, 4),
    (1, 3),
    (1, 2),
    (1, 1),
    (1, 0),
    (1, 6),
    (2, 5),
    (2, 4),
    (2, 3),
    (2, 2),
    (2, 1),
    (2, 0),
    (2, 6),
    (3, 5),
    (3, 4),
    (3, 3),
    (3, 2),
    (3, 1),
    (3, 0),
    (4, 3),
    (4, 2),
    (4, 1),
    (4, 0),
    (5, 0),
    (5, 1),
    (5, 2),
    (5, 3),
    (5, 4),
    (5, 5),
    (5, 6),
    (6, 0),
    (6, 1),
    (6, 2),
    (6, 3),
    (6, 4),
    (6, 5),
    (6, 6),
    (7, 0),
    (7, 1),
    (7, 2),
    (7, 3),
    (7, 4),
    (7, 5),
    (7, 6),
    (8, 0),
    (8, 1),
    (8, 2),
    (8, 3),
    (8, 4),
    (8, 5),
    (9, 0),
    (9, 1),
    (9, 2),
    (9, 3),
];

pub const KEY_LABELS: [&str; 62] = [
    "`", "1", "2", "3", "4", "5", "Print", "Esc", "Q", "W", "E", "R", "T", "Caps", "Tab", "A", "S", "D", "F", "G",
    "Del", "Shift", "Z", "X", "C", "V", "B", "Alt", "Ctrl", "Space", "NAV", "6", "7", "8", "9", "0", "-", "=", "Y",
    "U", "I", "O", "P", "[", "]", "H", "J", "K", "L", ";", "'", "\\", "N", "M", ",", ".", "/", "Shift", "Back",
    "Enter", "Win", "Alt",
];

pub fn index_of(row: u8, col: u8) -> Option<usize> {
    LAYOUT.iter().position(|&(r, c)| r == row && c == col)
}

pub fn key_of(index: usize) -> (u8, u8) {
    LAYOUT[index]
}
