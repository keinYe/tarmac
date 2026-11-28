//! Pixel <-> grid arithmetic, in plain f32 so it is unit-testable without a window.

/// Size of one cell in logical pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CellSize {
    pub width: f32,
    pub height: f32,
}

/// Grid dimensions in cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridSize {
    pub cols: u16,
    pub rows: u16,
}

pub const MIN_COLS: u16 = 2;
pub const MAX_COLS: u16 = 500;
pub const MIN_ROWS: u16 = 1;
pub const MAX_ROWS: u16 = 200;

/// How many whole cells fit in a viewport of `width` x `height` logical pixels, clamped to
/// daemon protocol limits (`COLS = 2..=500`, `ROWS = 1..=200`).
pub fn grid_size(width: f32, height: f32, cell: CellSize) -> GridSize {
    let fit = |extent: f32, step: f32, min: u16, max: u16| -> u16 {
        if !(extent.is_finite() && step > 0.0) || extent <= 0.0 {
            return min;
        }
        ((extent / step).floor() as u32).clamp(min as u32, max as u32) as u16
    };
    GridSize {
        cols: fit(width, cell.width, MIN_COLS, MAX_COLS),
        rows: fit(height, cell.height, MIN_ROWS, MAX_ROWS),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Half {
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ViewportCell {
    pub col: usize,
    pub row: usize,
    pub half: Half,
}

/// Maps a pointer position relative to the grid origin to a viewport cell, clamped into the grid.
pub fn pixel_to_cell(x: f32, y: f32, cell: CellSize, grid: GridSize) -> ViewportCell {
    let max_col = grid.cols.saturating_sub(1) as usize;
    let max_row = grid.rows.saturating_sub(1) as usize;
    let (col, half) = if x < 0.0 {
        (0, Half::Left)
    } else {
        let raw = (x / cell.width).floor() as usize;
        if raw > max_col {
            (max_col, Half::Right)
        } else {
            let within = x - raw as f32 * cell.width;
            (
                raw,
                if within < cell.width / 2.0 {
                    Half::Left
                } else {
                    Half::Right
                },
            )
        }
    };
    let row = if y < 0.0 {
        0
    } else {
        ((y / cell.height).floor() as usize).min(max_row)
    };
    ViewportCell { col, row, half }
}

pub fn viewport_to_line(row: usize, display_offset: usize) -> i32 {
    row as i32 - display_offset as i32
}

pub fn line_to_viewport(line: i32, display_offset: usize, rows: u16) -> Option<usize> {
    let row = line + display_offset as i32;
    (row >= 0 && row < rows as i32).then_some(row as usize)
}

pub fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

pub fn utf16_to_byte(s: &str, utf16: usize) -> usize {
    let mut count = 0;
    for (byte, c) in s.char_indices() {
        if count >= utf16 {
            return byte;
        }
        count += c.len_utf16();
    }
    s.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    const CELL: CellSize = CellSize {
        width: 9.0,
        height: 22.0,
    };

    #[test]
    fn grid_size_floors_and_clamps() {
        assert_eq!(
            grid_size(900.0, 440.0, CELL),
            GridSize {
                cols: 100,
                rows: 20
            }
        );
        assert_eq!(
            grid_size(908.9, 461.9, CELL),
            GridSize {
                cols: 100,
                rows: 20
            }
        );
        assert_eq!(
            grid_size(0.0, 0.0, CELL),
            GridSize {
                cols: MIN_COLS,
                rows: MIN_ROWS
            }
        );
        assert_eq!(
            grid_size(-5.0, f32::NAN, CELL),
            GridSize {
                cols: MIN_COLS,
                rows: MIN_ROWS
            }
        );
        assert_eq!(
            grid_size(100_000.0, 100_000.0, CELL),
            GridSize {
                cols: MAX_COLS,
                rows: MAX_ROWS
            }
        );
        let zero = CellSize {
            width: 0.0,
            height: 0.0,
        };
        assert_eq!(
            grid_size(100.0, 100.0, zero),
            GridSize {
                cols: MIN_COLS,
                rows: MIN_ROWS
            }
        );
    }

    #[test]
    fn pixel_to_cell_picks_cell_and_half() {
        let grid = GridSize { cols: 80, rows: 24 };
        assert_eq!(
            pixel_to_cell(0.0, 0.0, CELL, grid),
            ViewportCell {
                col: 0,
                row: 0,
                half: Half::Left
            }
        );
        assert_eq!(
            pixel_to_cell(4.4, 21.9, CELL, grid),
            ViewportCell {
                col: 0,
                row: 0,
                half: Half::Left
            }
        );
        assert_eq!(
            pixel_to_cell(4.5, 22.0, CELL, grid),
            ViewportCell {
                col: 0,
                row: 1,
                half: Half::Right
            }
        );
        assert_eq!(
            pixel_to_cell(9.0 * 10.0 + 8.0, 22.0 * 5.0, CELL, grid),
            ViewportCell {
                col: 10,
                row: 5,
                half: Half::Right
            }
        );
    }

    #[test]
    fn pixel_to_cell_clamps_outside_the_grid() {
        let grid = GridSize { cols: 80, rows: 24 };
        assert_eq!(
            pixel_to_cell(-30.0, -1.0, CELL, grid),
            ViewportCell {
                col: 0,
                row: 0,
                half: Half::Left
            }
        );
        assert_eq!(
            pixel_to_cell(5000.0, 5000.0, CELL, grid),
            ViewportCell {
                col: 79,
                row: 23,
                half: Half::Right
            }
        );
    }

    #[test]
    fn viewport_and_grid_lines_round_trip() {
        assert_eq!(viewport_to_line(0, 0), 0);
        assert_eq!(viewport_to_line(3, 10), -7);
        assert_eq!(line_to_viewport(-7, 10, 24), Some(3));
        assert_eq!(line_to_viewport(-11, 10, 24), None);
        assert_eq!(line_to_viewport(24, 0, 24), None);
        for offset in [0, 5, 100] {
            for row in 0..24 {
                assert_eq!(
                    line_to_viewport(viewport_to_line(row, offset), offset, 24),
                    Some(row)
                );
            }
        }
    }

    #[test]
    fn utf16_offsets() {
        assert_eq!(utf16_len("ni"), 2);
        assert_eq!(utf16_len("你好"), 2);
        assert_eq!(utf16_len("😀a"), 3);
        assert_eq!(utf16_to_byte("你好", 1), 3);
        assert_eq!(utf16_to_byte("😀a", 2), 4);
        assert_eq!(utf16_to_byte("ab", 9), 2);
    }
}
