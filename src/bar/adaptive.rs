//! Compaction is per display. Keep the plugin's original line and click handler intact.
use super::{Hit, Piece};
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

// 按原始宽度判断，避免跨岛搬动、裁短旧插件或压成图标以后，误以为全部放得下。
fn crowded(w: [f32; 3], width: f32, space: Option<[f32; 3]>) -> [bool; 3] {
    if let Some(limits) = space {
        return [w[0] > limits[0], false, w[2] > limits[2]];
    }
    // 中间可以左移，不能右移。右侧最多占整条的四分之三。
    let right = width * 0.75;
    let total = w[0] + w[1] + w[2].min(right) > width;
    let left = total || (w[1] > 0. && w[0] > (width - w[1]) * 0.5);
    [left, left, total || w[2] > right]
}

/// 在原插件组的末尾预留一个入口。菜单沿用屏上原有顺序，与压缩优先级无关。
pub(super) fn reserve(
    zones: &mut [Vec<Piece>; 3],
    width: f32,
    space: Option<[f32; 3]>,
    button: impl FnOnce() -> Piece,
) -> Vec<usize> {
    let tight = crowded(std::array::from_fn(|z| zones[z].iter().map(|p| p.w).sum()), width, space);
    let Some((z, last)) = (0..3).filter(|&z| tight[z]).find_map(|z| {
        zones[z].iter().rposition(|p| matches!(p.hit, Hit::Plug(_))).map(|i| (z, i))
    }) else {
        return vec![];
    };
    let mut ids = vec![];
    for p in zones.iter().flatten() {
        if let Hit::Plug(i) = p.hit {
            if !ids.contains(&i) { ids.push(i); }
        }
    }
    zones[z].insert(last + 1, button());
    ids
}

pub(super) fn fit(
    zones: &mut [Vec<Piece>; 3],
    width: f32,
    space: Option<[f32; 3]>,
    options: impl Fn(usize) -> Options,
) -> HashMap<usize, Mode> {
    let mut widths: [f32; 3] = std::array::from_fn(|z| zones[z].iter().map(|p| p.w).sum());
    let mut modes = HashMap::new();
    let mut tight = crowded(widths, width, space);
    if !tight.contains(&true) {
        return modes;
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
    'outer: for stage in 0..3 {
        for &(z, j, i, ref opt) in &candidates {
            if !tight.contains(&true) {
                break 'outer;
            }
            if !tight[z] {
                continue;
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
                2 => 0.,
                _ => continue,
            };
            widths[z] += next - p.w;
            p.w = next;
            tight = crowded(widths, width, space);
        }
    }
    for row in zones {
        row.retain(|p| p.w > 0. || !matches!(p.hit, Hit::Plug(_)));
    }
    modes
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{arrange_bar, balance, D};

    fn button() -> Piece {
        Piece { w: 54., hit: Hit::PluginOverflow, d: D::Glyph(0xE712) }
    }

    #[test]
    fn moved_and_clipped_plugins_still_have_their_original_menu() {
        for right in [360., 160.] {
            let limits = [360., 80., right];
            let width = limits.iter().sum();
            let mut rows = [
                vec![Piece { w: 90., hit: Hit::App, d: D::Gap }],
                vec![Piece { w: 80., hit: Hit::Gap, d: D::Gap }],
                vec![Piece { w: 160., hit: Hit::Clock, d: D::Gap }],
            ];
            for i in [7, 5, 9] {
                rows[0].push(Piece { w: 100., hit: Hit::Plug(i), d: D::Plug(i) });
            }
            assert_eq!(reserve(&mut rows, width, Some(limits), button), [7, 5, 9]);
            let [l, _, r] = &mut rows;
            balance(l, r, limits, |_| true);
            assert_eq!(r.len(), if right == 360. { 2 } else { 1 });
            let pos = arrange_bar(&mut rows, 0., width, Some(limits));
            assert_eq!(rows[0][pos[0].2 - 1].hit, Hit::PluginOverflow);
        }
    }

    #[test]
    fn plugin_menu_survives_tray_and_fixed_modules_on_either_side() {
        for z in [0, 1, 2] {
            let mut rows: [Vec<Piece>; 3] = Default::default();
            let row = &mut rows[z];
            let fixed = Piece { w: 300., hit: Hit::App, d: D::Gap };
            row.push(Piece { w: 120., hit: Hit::Plug(7), d: D::Plug(7) });
            row.insert(if z == 2 { 1 } else { 0 }, fixed);
            for i in 0..16 {
                rows[2].push(Piece { w: 27., hit: Hit::Tray(1, i), d: D::Tray(i as usize) });
            }
            assert_eq!(reserve(&mut rows, 400., None, button), [7]);
            fit(&mut rows, 400., None, |_| Options { priority: 50, short: 0., icon: 0. });
            let pos = arrange_bar(&mut rows, 0., 400., None);
            let shown: Vec<_> = pos.iter().enumerate().flat_map(|(z, &(_, a, b))| {
                rows[z][a..b].iter().map(|p| &p.hit)
            }).collect();
            assert_eq!(shown.iter().filter(|h| ***h == Hit::PluginOverflow).count(), 1);
            assert!(shown.contains(&&Hit::More));
        }
    }
    #[test]
    fn keep_left_plugins_clear_of_the_centred_clock() {
        let p = |w, hit| Piece { w, hit, d: D::Gap };
        let mut rows = [
            vec![p(80., Hit::Logo), p(140., Hit::Plug(0))],
            vec![p(60., Hit::Clock)],
            vec![p(60., Hit::Plug(1))],
        ];
        let m = fit(&mut rows, 400., None, |_| Options {
            priority: 50,
            short: 75.,
            icon: 28.,
        });
        assert_eq!(m.get(&0), Some(&Mode::Short));
        assert!(!m.contains_key(&1));
    }

    #[test]
    fn compact_before_hiding_and_respect_order() {
        for (width, expected) in [
            (360., None),
            (330., Some(Mode::Short)),
            (280., Some(Mode::Short)),
            (210., Some(Mode::Icon)),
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
            let ids = reserve(&mut rows, width, None, button);
            let m = fit(&mut rows, width, None, |i| Options {
                priority: [99, 10, 50][i],
                short: 50.,
                icon: 32.,
            });
            assert_eq!(m.get(&1).copied(), expected);
            assert_eq!(rows[2].len(), if expected.is_some() { 4 } else { 3 });
            if expected.is_some() {
                assert_eq!(ids, [0, 1, 2]);
                assert_eq!(rows[2].last().unwrap().hit, Hit::PluginOverflow);
            } else {
                assert!(ids.is_empty());
            }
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
        assert_eq!(reserve(&mut rows, 200., None, button), [0, 1, 2]);
        fit(&mut rows, 200., None, |i| Options {
            priority: [101, 10, 50][i],
            short: 0.,
            icon: 0.,
        });
        assert_eq!(rows[2].len(), 2);
        assert_eq!(rows[2][0].hit, Hit::Plug(0));
        assert_eq!(rows[2][1].hit, Hit::PluginOverflow);
    }
}
