//! Compaction is per display. Keep the plugin's original line and click handler intact.
use super::{Hit, Piece, D};
use std::collections::HashMap;

pub(super) struct Options {
    pub priority: u8,
    pub short: f32,
    pub icon: f32,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    Short,
    Icon,
}

pub(super) fn fit(
    zones: &mut [Vec<Piece>; 3],
    width: f32,
    space: Option<[f32; 3]>,
    options: impl Fn(usize) -> Options,
) -> (HashMap<usize, Mode>, Vec<usize>) {
    let mut widths: [f32; 3] = std::array::from_fn(|z| zones[z].iter().map(|p| p.w).sum());
    let limit = space.map_or(width * 0.75, |limits| limits[2]);
    let fits = |w: &[f32; 3]| {
        w[2] <= limit
            && if let Some(limits) = space {
                w[0] <= limits[0]
            } else {
                w.iter().sum::<f32>() <= width && (w[1] == 0. || w[0] <= (width - w[1]) / 2.)
            }
    };
    let mut modes = HashMap::new();
    let mut hidden = vec![];
    if fits(&widths) {
        return (modes, hidden);
    }
    let mut candidates = Vec::new();
    for (z, row) in zones.iter().enumerate() {
        for (j, p) in row.iter().enumerate() {
            if let Hit::Plug(i) = p.hit {
                candidates.push((z, j, i, options(i)));
            }
        }
    }
    candidates.sort_by_key(|x| x.3.priority);
    let mut more = None;
    'outer: for stage in 0..3 {
        for &(z, j, i, ref opt) in &candidates {
            if fits(&widths) {
                break 'outer;
            }
            if space.is_some_and(|limits| widths[z] <= limits[z]) {
                continue;
            }
            if space.is_none() {
                // The centre is allowed to slide left, but never right (see arrange).
                if widths[2] > limit && z != 2 {
                    continue;
                }
                if widths[2] <= limit && widths.iter().sum::<f32>() <= width && z == 2 {
                    continue;
                }
            }
            let p = &mut zones[z][j];
            let next = match stage {
                0 if opt.short > 0. && opt.short < p.w => {
                    modes.insert(i, Mode::Short);
                    opt.short
                }
                1 if opt.icon > 0. && opt.icon < p.w => {
                    modes.insert(i, Mode::Icon);
                    opt.icon
                }
                2 => {
                    hidden.push(i);
                    if more.is_none() {
                        more = Some((z, j));
                        widths[z] += 28.;
                    }
                    0.
                }
                _ => continue,
            };
            widths[z] += next - p.w;
            p.w = next;
        }
    }
    if let Some((z, j)) = more {
        zones[z][j] = Piece {
            w: 28.,
            hit: Hit::PluginOverflow,
            d: D::Glyph(0xE712),
        };
        for row in zones {
            row.retain(|p| p.w > 0. || !matches!(p.hit, Hit::Plug(_)));
        }
    }
    (modes, hidden)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keep_left_plugins_clear_of_the_centred_clock() {
        let p = |w, hit| Piece { w, hit, d: D::Gap };
        let mut rows = [
            vec![p(80., Hit::Logo), p(140., Hit::Plug(0))],
            vec![p(60., Hit::Clock)],
            vec![p(60., Hit::Plug(1))],
        ];
        let (m, hidden) = fit(&mut rows, 400., None, |_| Options {
            priority: 50,
            short: 75.,
            icon: 28.,
        });
        assert_eq!(m.get(&0), Some(&Mode::Short));
        assert!(!m.contains_key(&1) && hidden.is_empty());
    }

    #[test]
    fn compact_before_hiding_and_respect_order() {
        for (width, expected) in [
            (360., None),
            (280., Some(Mode::Short)),
            (230., Some(Mode::Short)),
            (180., Some(Mode::Icon)),
        ] {
            let mut rows = [
                vec![],
                vec![],
                (0..3)
                    .map(|i| Piece {
                        w: 90.,
                        hit: Hit::Plug(i),
                        d: D::Plug(i),
                    })
                    .collect(),
            ];
            let (m, hidden) = fit(&mut rows, width, None, |i| Options {
                priority: [99, 10, 50][i],
                short: 50.,
                icon: 32.,
            });
            assert_eq!(m.get(&1).copied(), expected);
            assert!(hidden.is_empty());
        }
        let mut rows = [
            vec![],
            vec![],
            (0..3)
                .map(|i| Piece {
                    w: 90.,
                    hit: Hit::Plug(i),
                    d: D::Plug(i),
                })
                .collect(),
        ];
        let (_, hidden) = fit(&mut rows, 180., None, |i| Options {
            priority: [101, 10, 50][i],
            short: 0.,
            icon: 0.,
        });
        assert_eq!(hidden, [1, 2]);
        assert_eq!(rows[2][0].hit, Hit::Plug(0));
        assert_eq!(rows[2][1].hit, Hit::PluginOverflow);
    }
}
