//! Keyframe: valori di un elemento che cambiano nel tempo. Ogni proprietà
//! animabile ha i suoi key; senza key vale il valore statico dell'elemento.

use serde::{Deserialize, Serialize};

use crate::project::Item;

/// Proprietà animabili.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Prop {
    X,
    Y,
    Scale,
    Rotation,
    Opacity,
    Volume,
    Exposure,
    Contrast,
    Saturation,
    Temperature,
    Tint,
    Vignette,
}

impl Prop {
    pub const ALL: [Prop; 12] = [
        Prop::X,
        Prop::Y,
        Prop::Scale,
        Prop::Rotation,
        Prop::Opacity,
        Prop::Volume,
        Prop::Exposure,
        Prop::Contrast,
        Prop::Saturation,
        Prop::Temperature,
        Prop::Tint,
        Prop::Vignette,
    ];
}

/// Andamento dal key al successivo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Ease {
    #[default]
    Linear,
    /// Parte e arriva piano (smoothstep).
    Smooth,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Key {
    pub prop: Prop,
    /// Dall'inizio dell'elemento.
    pub t_us: i64,
    pub value: f32,
    #[serde(default)]
    pub ease: Ease,
}

impl Item {
    /// Valore statico (senza key) di `prop`.
    pub fn base_value(&self, prop: Prop) -> f32 {
        let g = &self.grade;
        match prop {
            Prop::X => self.x,
            Prop::Y => self.y,
            Prop::Scale => self.scale,
            Prop::Rotation => self.rotation,
            Prop::Opacity => self.opacity,
            Prop::Volume => self.volume,
            Prop::Exposure => g.exposure,
            Prop::Contrast => g.contrast,
            Prop::Saturation => g.saturation,
            Prop::Temperature => g.temperature,
            Prop::Tint => g.tint,
            Prop::Vignette => g.vignette,
        }
    }

    /// Imposta il valore statico di `prop`.
    pub fn set_base_value(&mut self, prop: Prop, v: f32) {
        let g = &mut self.grade;
        match prop {
            Prop::X => self.x = v,
            Prop::Y => self.y = v,
            Prop::Scale => self.scale = v,
            Prop::Rotation => self.rotation = v,
            Prop::Opacity => self.opacity = v,
            Prop::Volume => self.volume = v,
            Prop::Exposure => g.exposure = v,
            Prop::Contrast => g.contrast = v,
            Prop::Saturation => g.saturation = v,
            Prop::Temperature => g.temperature = v,
            Prop::Tint => g.tint = v,
            Prop::Vignette => g.vignette = v,
        }
    }

    /// Key di `prop` in ordine di tempo, anche quelli rimasti fuori
    /// dall'elemento dopo un taglio: danno ancora la forma della curva, così
    /// tagliare non cambia l'animazione della parte che resta.
    pub fn keys_of(&self, prop: Prop) -> Vec<Key> {
        let mut v: Vec<Key> = self
            .keys
            .iter()
            .filter(|k| k.prop == prop)
            .copied()
            .collect();
        v.sort_by_key(|k| k.t_us);
        v
    }

    /// Key dentro l'elemento (quelli da mostrare e modificare).
    pub fn visible_keys(&self) -> impl Iterator<Item = &Key> {
        self.keys
            .iter()
            .filter(|k| (0..=self.dur_us).contains(&k.t_us))
    }

    /// Ha key per `prop`.
    pub fn animated(&self, prop: Prop) -> bool {
        self.keys.iter().any(|k| k.prop == prop)
    }

    /// Valore di `prop` a `t_us` dall'inizio dell'elemento.
    pub fn value_at(&self, prop: Prop, t_us: i64) -> f32 {
        let keys = self.keys_of(prop);
        let (Some(first), Some(last)) = (keys.first(), keys.last()) else {
            return self.base_value(prop);
        };
        if t_us <= first.t_us {
            return first.value;
        }
        if t_us >= last.t_us {
            return last.value;
        }
        let i = keys.partition_point(|k| k.t_us <= t_us);
        let (a, b) = (keys[i - 1], keys[i]);
        let mut x = (t_us - a.t_us) as f32 / (b.t_us - a.t_us).max(1) as f32;
        if a.ease == Ease::Smooth {
            x = x * x * (3.0 - 2.0 * x);
        }
        a.value + (b.value - a.value) * x
    }

    /// Cambia `prop` a `t_us`: se è animata scrive il key lì, altrimenti il
    /// valore statico.
    pub fn set_value(&mut self, prop: Prop, t_us: i64, v: f32) {
        if self.animated(prop) {
            self.set_key(prop, t_us, v);
        } else {
            self.set_base_value(prop, v);
        }
    }

    /// Tempo del key di `prop` entro `tol` da `t_us`.
    pub fn key_near(&self, prop: Prop, t_us: i64, tol: i64) -> Option<i64> {
        self.keys
            .iter()
            .filter(|k| k.prop == prop && (k.t_us - t_us).abs() <= tol)
            .min_by_key(|k| (k.t_us - t_us).abs())
            .map(|k| k.t_us)
    }

    /// Tempo della testina `t` (sulla timeline) dentro l'elemento: fuori
    /// dall'elemento vale il bordo, come si vede in anteprima.
    pub fn rel(&self, t: i64) -> i64 {
        (t - self.start_us).clamp(0, self.dur_us)
    }

    /// Diamante: aggiunge un key a `t_us` col valore di quel momento, o
    /// toglie quello vicino (entro `tol`). Posizione = X e Y insieme; la
    /// scala fissa anche la posizione, così si scala attorno al centro.
    pub fn toggle_key(&mut self, prop: Prop, t_us: i64, tol: i64) {
        let group: &[Prop] = match prop {
            Prop::X | Prop::Y => &[Prop::X, Prop::Y],
            Prop::Scale => &[Prop::Scale, Prop::X, Prop::Y],
            _ => std::slice::from_ref(&prop),
        };
        match self.key_near(prop, t_us, tol) {
            Some(t) => {
                let removed: &[Prop] = if prop == Prop::Scale {
                    &[Prop::Scale]
                } else {
                    group
                };
                for &p in removed {
                    let v = self.value_at(p, t);
                    if let Some(t) = self.key_near(p, t, tol) {
                        self.remove_key(p, t);
                    }
                    self.drop_hidden(p, v);
                }
            }
            None => {
                for &p in group {
                    let v = self.value_at(p, t_us);
                    self.set_key(p, t_us, v);
                }
            }
        }
    }

    /// Senza key visibili `prop` torna statica col valore `v` (quello del
    /// key appena tolto): i key rimasti fuori dall'elemento non la muovono più.
    fn drop_hidden(&mut self, prop: Prop, v: f32) {
        let visible = self
            .keys
            .iter()
            .any(|k| k.prop == prop && (0..=self.dur_us).contains(&k.t_us));
        if !visible && self.animated(prop) {
            self.keys.retain(|k| k.prop != prop);
            self.set_base_value(prop, v);
        }
    }

    /// Toglie tutti i key a `t_us` (un diamante della timeline).
    pub fn remove_keys_at(&mut self, t_us: i64) {
        let props: Vec<(Prop, f32)> = self
            .keys
            .iter()
            .filter(|k| k.t_us == t_us)
            .map(|k| (k.prop, k.value))
            .collect();
        self.keys.retain(|k| k.t_us != t_us);
        for (p, v) in props {
            self.drop_hidden(p, v);
        }
    }

    /// Scala a `v` a `t_us` tenendo fermo il centro. Con la scala animata
    /// scrive anche i key della posizione in quel punto.
    pub fn set_scale_centered(&mut self, t_us: i64, v: f32) {
        self.set_scale_around(t_us, v, (0.0, 0.0));
    }

    /// Come `set_scale_centered`, ma resta fermo il punto `fixed`: da -1 a 1
    /// sui due lati dell'elemento, (0, 0) è il centro e (-1, -1) l'angolo in
    /// alto a sinistra.
    pub fn set_scale_around(&mut self, t_us: i64, v: f32, fixed: (f32, f32)) {
        let (w, h) = self.source.size();
        let old = self.value_at(Prop::Scale, t_us);
        let d = (old - v) / 2.0;
        let (dx, dy) = (w as f32 * d, h as f32 * d);
        // Il centro si sposta verso il punto fermo, nel verso dell'elemento.
        let (ax, ay) = (dx * fixed.0, dy * fixed.1);
        let (sin, cos) = self.value_at(Prop::Rotation, t_us).to_radians().sin_cos();
        let x = self.value_at(Prop::X, t_us) + dx + ax * cos - ay * sin;
        let y = self.value_at(Prop::Y, t_us) + dy + ax * sin + ay * cos;
        if self.animated(Prop::Scale) {
            self.set_key(Prop::Scale, t_us, v);
            self.set_key(Prop::X, t_us, x);
            self.set_key(Prop::Y, t_us, y);
        } else {
            self.scale = v;
            self.set_value(Prop::X, t_us, x);
            self.set_value(Prop::Y, t_us, y);
        }
    }

    /// Key di `prop` a `t_us` (stesso tempo = si sostituisce il valore).
    pub fn set_key(&mut self, prop: Prop, t_us: i64, value: f32) {
        match self
            .keys
            .iter_mut()
            .find(|k| k.prop == prop && k.t_us == t_us)
        {
            Some(k) => k.value = value,
            None => self.keys.push(Key {
                prop,
                t_us,
                value,
                ease: Ease::Linear,
            }),
        }
    }

    pub fn remove_key(&mut self, prop: Prop, t_us: i64) {
        self.keys.retain(|k| !(k.prop == prop && k.t_us == t_us));
    }

    /// Key di `prop` a `t_us`, se c'è.
    pub fn key_mut(&mut self, prop: Prop, t_us: i64) -> Option<&mut Key> {
        self.keys
            .iter_mut()
            .find(|k| k.prop == prop && k.t_us == t_us)
    }

    /// Key della parte destra di un taglio a `cut` (dall'inizio): tutti,
    /// spostati, così la curva resta identica in entrambe le metà.
    pub(crate) fn split_keys(&self, cut: i64) -> Vec<Key> {
        self.keys
            .iter()
            .map(|k| Key {
                t_us: k.t_us - cut,
                ..*k
            })
            .collect()
    }

    /// Angolo `corner` (-1 o 1 sui due lati) sul canvas.
    pub fn corner_at(&self, t_us: i64, corner: (f32, f32)) -> (f32, f32) {
        let v = |p| self.value_at(p, t_us);
        let (w, h) = self.source.size();
        let (w, h) = (
            w as f32 * v(Prop::Scale) / 2.0,
            h as f32 * v(Prop::Scale) / 2.0,
        );
        let (sin, cos) = v(Prop::Rotation).to_radians().sin_cos();
        let (x, y) = (w * corner.0, h * corner.1);
        (
            v(Prop::X) + w + x * cos - y * sin,
            v(Prop::Y) + h + x * sin + y * cos,
        )
    }

    /// Scala che porta l'angolo `corner` più vicino possibile a `to` (canvas)
    /// con quello opposto fermo e le proporzioni di prima.
    pub fn scale_toward(&self, t_us: i64, corner: (f32, f32), to: (f32, f32)) -> f32 {
        let (ox, oy) = self.corner_at(t_us, (-corner.0, -corner.1));
        let (sin, cos) = self.value_at(Prop::Rotation, t_us).to_radians().sin_cos();
        let (dx, dy) = (to.0 - ox, to.1 - oy);
        // Nel verso dell'elemento, poi sulla sua diagonale.
        let (x, y) = (dx * cos + dy * sin, dy * cos - dx * sin);
        let (w, h) = self.source.size();
        let (w, h) = (w.max(1) as f32, h.max(1) as f32);
        (x * w * corner.0 + y * h * corner.1) / (w * w + h * h)
    }

    /// La durata è cambiata di `ratio` volte con la velocità: i key restano
    /// sullo stesso punto del video.
    pub(crate) fn scale_keys(&mut self, ratio: f64) {
        for k in &mut self.keys {
            k.t_us = (k.t_us as f64 * ratio).round() as i64;
        }
    }

    /// L'inizio dell'elemento si è spostato di `delta`: i key restano fermi
    /// sul video.
    pub(crate) fn shift_keys(&mut self, delta: i64) {
        for k in &mut self.keys {
            k.t_us -= delta;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::{Project, Source};

    fn item() -> Item {
        Item::new(
            Source::Image {
                path: "a.png".into(),
                w: 100,
                h: 100,
                gif_us: 0,
            },
            1_000_000,
            0,
            4_000_000,
        )
    }

    #[test]
    fn linear_half_is_average() {
        let mut it = item();
        it.set_key(Prop::X, 0, 0.0);
        it.set_key(Prop::X, 2_000_000, 100.0);
        assert_eq!(it.value_at(Prop::X, 1_000_000), 50.0);
        // Prima del primo e dopo l'ultimo: il più vicino.
        assert_eq!(it.value_at(Prop::X, -5), 0.0);
        assert_eq!(it.value_at(Prop::X, 3_000_000), 100.0);
    }

    #[test]
    fn smooth_quarter() {
        let mut it = item();
        it.set_key(Prop::Opacity, 0, 0.0);
        it.set_key(Prop::Opacity, 2_000_000, 1.0);
        it.key_mut(Prop::Opacity, 0).unwrap().ease = Ease::Smooth;
        assert!((it.value_at(Prop::Opacity, 500_000) - 0.15625).abs() < 1e-6);
    }

    #[test]
    fn one_key_is_constant_and_no_key_is_static() {
        let mut it = item();
        it.scale = 0.5;
        assert_eq!(it.value_at(Prop::Scale, 0), 0.5);
        it.set_key(Prop::Scale, 1_000_000, 2.0);
        assert_eq!(it.value_at(Prop::Scale, 0), 2.0);
        assert_eq!(it.value_at(Prop::Scale, 3_000_000), 2.0);
        // Stesso tempo: sostituisce.
        it.set_key(Prop::Scale, 1_000_000, 3.0);
        assert_eq!(it.keys.len(), 1);
        it.remove_key(Prop::Scale, 1_000_000);
        assert_eq!(it.value_at(Prop::Scale, 0), 0.5);
    }

    fn keyed_project() -> (Project, u64) {
        let mut p = Project::from_clip("a.mp4".as_ref(), 1920, 1080, 60, 10_000_000, 0);
        let id = p.tracks[0].items[0].id;
        let it = p.item_mut(id).unwrap();
        it.set_key(Prop::X, 2_000_000, 0.0);
        it.set_key(Prop::X, 6_000_000, 400.0);
        it.key_mut(Prop::X, 2_000_000).unwrap().ease = Ease::Smooth;
        (p, id)
    }

    #[test]
    fn keys_outside_after_trim_are_hidden_but_keep_the_curve() {
        let (mut p, id) = keyed_project();
        let before = p.item(id).unwrap().value_at(Prop::X, 3_000_000);
        p.trim_end(id, 4_000_000);
        let it = p.item(id).unwrap();
        // Si vede solo il key a 2 s; la parte rimasta si muove come prima.
        assert_eq!(it.visible_keys().count(), 1);
        assert_eq!(it.value_at(Prop::X, 3_000_000), before);
    }

    #[test]
    fn trim_start_moves_keys() {
        let (mut p, id) = keyed_project();
        let before = p.item(id).unwrap().value_at(Prop::X, 4_000_000);
        p.trim_start(id, 1_000_000);
        let it = p.item(id).unwrap();
        assert_eq!(it.keys_of(Prop::X)[0].t_us, 1_000_000);
        // Stesso punto del video, stesso valore.
        assert_eq!(it.value_at(Prop::X, 3_000_000), before);
    }

    #[test]
    fn split_keeps_the_animation() {
        let (mut p, id) = keyed_project();
        let at = |p: &Project, t: i64| {
            let it = p.tracks[0]
                .items
                .iter()
                .find(|i| i.start_us <= t && t < i.end_us())
                .unwrap();
            it.value_at(Prop::X, t - it.start_us)
        };
        let before: Vec<f32> = (0..10).map(|s| at(&p, s * 1_000_000 + 500_000)).collect();
        let right = p.split(id, 3_000_000).unwrap();
        let after: Vec<f32> = (0..10).map(|s| at(&p, s * 1_000_000 + 500_000)).collect();
        for (b, a) in before.iter().zip(&after) {
            assert!((b - a).abs() < 1e-3, "{before:?} != {after:?}");
        }
        // A destra si vede solo il key a 6 s (3 s dal suo inizio).
        let r = p.item(right).unwrap();
        assert_eq!(
            r.visible_keys().map(|k| k.t_us).collect::<Vec<_>>(),
            [3_000_000]
        );
        let l = p.item(id).unwrap();
        assert_eq!(
            l.visible_keys().map(|k| k.t_us).collect::<Vec<_>>(),
            [2_000_000]
        );
    }

    #[test]
    fn diamond_adds_and_removes_and_values_follow_keys() {
        let mut it = item();
        it.x = 10.0;
        it.set_value(Prop::X, 0, 20.0);
        assert_eq!(
            (it.x, it.keys.len()),
            (20.0, 0),
            "senza key: valore statico"
        );
        it.toggle_key(Prop::X, 1_000_000, 8_000);
        assert_eq!(it.keys_of(Prop::X)[0].value, 20.0);
        it.set_value(Prop::X, 2_000_000, 80.0);
        assert_eq!(it.keys_of(Prop::X).len(), 2, "animata: scrive un key");
        assert_eq!(it.x, 20.0);
        it.toggle_key(Prop::X, 2_005_000, 8_000);
        assert_eq!(
            it.keys_of(Prop::X).len(),
            1,
            "vicino alla testina: lo toglie"
        );
        it.keys.clear();
        it.set_key(Prop::Opacity, 1_000_000, 0.5);
        it.remove_keys_at(1_000_000);
        assert!(it.keys.is_empty());
    }

    #[test]
    fn dragging_a_corner_keeps_the_opposite_one() {
        for rot in [0.0, 30.0, 135.0] {
            for corner in [(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
                let mut it = item();
                (it.x, it.y, it.rotation) = (40.0, 70.0, rot);
                let opposite = (-corner.0, -corner.1);
                let still = it.corner_at(0, opposite);
                let from = it.corner_at(0, corner);
                assert!((it.scale_toward(0, corner, from) - 1.0).abs() < 1e-4);
                // Lungo la diagonale, il doppio più lontano.
                let to = (2.0 * from.0 - still.0, 2.0 * from.1 - still.1);
                let v = it.scale_toward(0, corner, to);
                assert!((v - 2.0).abs() < 1e-4, "{rot} {corner:?}: {v}");
                it.set_scale_around(0, v, opposite);
                for (a, b) in [
                    (it.corner_at(0, opposite), still),
                    (it.corner_at(0, corner), to),
                ] {
                    assert!((a.0 - b.0).abs() < 0.01 && (a.1 - b.1).abs() < 0.01);
                }
            }
        }
    }

    #[test]
    fn scale_keys_keep_the_centre() {
        let mut it = item();
        let centre = |it: &Item, t| {
            (
                it.value_at(Prop::X, t) + 100.0 * it.value_at(Prop::Scale, t) / 2.0,
                it.value_at(Prop::Y, t) + 100.0 * it.value_at(Prop::Scale, t) / 2.0,
            )
        };
        it.toggle_key(Prop::Scale, 0, 8_000);
        it.set_scale_centered(2_000_000, 2.0);
        assert_eq!(it.value_at(Prop::Scale, 0), 1.0);
        assert_eq!(it.value_at(Prop::Scale, 2_000_000), 2.0);
        assert_eq!(centre(&it, 0), (50.0, 50.0));
        assert_eq!(centre(&it, 2_000_000), (50.0, 50.0));
        assert_eq!((it.x, it.y), (0.0, 0.0), "il valore statico non cambia");
    }

    #[test]
    fn position_diamond_keys_x_and_y() {
        let mut it = item();
        it.toggle_key(Prop::X, 0, 8_000);
        assert!(it.animated(Prop::X) && it.animated(Prop::Y));
        it.toggle_key(Prop::X, 0, 8_000);
        assert!(it.keys.is_empty());
    }

    #[test]
    fn removing_last_visible_key_drops_hidden_ones() {
        let mut it = item();
        it.set_key(Prop::X, 0, 0.0);
        it.set_key(Prop::X, 3_000_000, 300.0);
        it.dur_us = 1_000_000; // il key a 3 s resta fuori
        it.toggle_key(Prop::X, 0, 8_000);
        assert!(
            !it.animated(Prop::X),
            "nessun key invisibile che muove ancora"
        );
        assert_eq!(it.x, 0.0, "resta il valore del key tolto");
        assert_eq!(it.rel(-5), 0);
        assert_eq!(it.rel(9_000_000), 1_000_000);
    }
}
