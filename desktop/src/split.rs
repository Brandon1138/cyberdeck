//! Keep a usable composer even at the minimum macOS window width.
//! Fractions are user preferences. Clamping a small window leaves them intact.
#[derive(Clone, Copy, PartialEq)]
pub enum Edge {
    Fleet,
    Workspace,
}
#[derive(Default)]
pub struct Split {
    pub dragging: Option<Edge>,
    fleet: [Option<f32>; 4],
    workspace: Option<f32>,
}
#[derive(Debug)]
pub struct Widths {
    pub left: f32,
    pub right: f32,
}

impl Split {
    pub fn widths(&self, width: f32, sidebar: bool, wide: bool, files: bool) -> Widths {
        let minimum = if sidebar { 204. } else { 0. };
        let chat = 306.;
        let right = if files {
            let ideal = self.workspace.unwrap_or(if sidebar { 0.45 } else { 0.52 });
            (ideal * width).clamp(340., (width - minimum - chat).max(340.))
        } else {
            0.
        };
        let preset = match (wide, files) {
            (false, false) => (width * 0.21).clamp(245., 324.),
            (false, true) => (width * 0.20).clamp(204., 305.),
            (true, false) => width * 0.49,
            (true, true) => (width * 0.27).min(535.),
        };
        let left = if sidebar {
            let wished = self.fleet[wide as usize * 2 + files as usize]
                .map_or(preset, |share| share * width);
            wished.clamp(minimum, (width - right - chat).max(minimum))
        } else {
            0.
        };
        Widths { left, right }
    }
    pub fn change(&mut self, edge: Edge, wide: bool, files: bool, share: Option<f32>) {
        match edge {
            Edge::Fleet => self.fleet[wide as usize * 2 + files as usize] = share,
            Edge::Workspace => self.workspace = share.map(|x| 1. - x),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn split_preserves_composer_and_restores_preset() {
        let mut split = Split::default();
        for width in [860., 1024., 1280., 1512., 2880.] {
            for wide in [false, true] {
                for files in [false, true] {
                    for fraction in [Some(-1.), Some(2.), None] {
                        split.change(Edge::Fleet, wide, files, fraction);
                        split.change(Edge::Workspace, wide, files, fraction);
                        let widths = split.widths(width, true, wide, files);
                        assert!(
                            widths.left >= 204. && width - widths.left - widths.right >= 305.99
                        );
                        assert!(if files {
                            widths.right >= 340.
                        } else {
                            widths.right == 0.
                        });
                    }
                }
            }
        }
        assert_eq!(split.widths(1000., true, true, false).left, 490.);
    }
}
