use gpui::{
    fill, hsla, point, px, quad, size, App, BorderStyle, Bounds, Corners, Edges, Element,
    ElementId, GlobalElementId, Hsla, InspectorElementId, LayoutId, PathBuilder, Pixels, Point,
    Style, Window,
};
use std::f32::consts::{PI, TAU};

/// GPU-accelerated Spacetime Portal / Vortex element rendered on top of a
/// terminal pane or SFTP drawer while dragging a file to upload (and briefly
/// during the post-drop implosion shockwave).
///
/// The vortex tracks the live cursor position (`cursor_local`) at 60fps:
/// - Soft dimensional ambient tint across the drop zone
/// - Concentric pulsing cosmic aura rings (violet -> indigo -> cyan)
/// - 6 logarithmic spiral vortex arms rotating continuously inward
/// - Counter-rotating outer dimensional rune arcs
/// - 24 stardust particles spiraling from the rim into the event horizon
/// - Deep obsidian singularity core with glowing cyan/violet rim
/// - Post-drop implosion + expanding shockwave ring (`burst_progress`)
pub struct PortalVortexElement {
    /// Local cursor position inside this overlay's bounds (falls back to center).
    pub cursor_local: Option<Point<Pixels>>,
    /// Continuous animation clock in seconds (drives 60fps rotation & particles).
    pub time_secs: f32,
    /// `None` while hovering with a dragged file; `Some(0.0..=1.0)` during the
    /// ~420ms post-drop implosion + shockwave animation.
    pub burst_progress: Option<f32>,
    /// Whether the app is currently using a light theme (tunes backdrop & contrast).
    pub is_light: bool,
}

impl Element for PortalVortexElement {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = gpui::relative(1.0).into();
        style.size.height = gpui::relative(1.0).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        _cx: &mut App,
    ) {
        let w = f32::from(bounds.size.width).max(1.0);
        let h = f32::from(bounds.size.height).max(1.0);
        let ox = f32::from(bounds.origin.x);
        let oy = f32::from(bounds.origin.y);

        // Center follows the live cursor inside the pane, gently padded from edges.
        let (local_x, local_y) = match self.cursor_local {
            Some(pt) => (
                f32::from(pt.x).clamp(48.0_f32.min(w * 0.5), (w - 48.0).max(w * 0.5)),
                f32::from(pt.y).clamp(48.0_f32.min(h * 0.5), (h - 48.0).max(h * 0.5)),
            ),
            None => (w * 0.5, h * 0.5),
        };
        let cx = ox + local_x;
        let cy = oy + local_y;

        let t = self.time_secs;
        let burst = self.burst_progress;

        // Vortex scale & global opacity:
        // - Hovering: gentle breathing pulse around 1.0
        // - Bursting (post-drop): vortex collapses inward into singularity
        let (vortex_scale, vortex_alpha) = match burst {
            Some(p) => {
                let p = p.clamp(0.0, 1.0);
                let collapse = (1.0 - p).powf(1.65);
                (collapse, (1.0 - p).powf(1.2))
            }
            None => {
                let pulse = 1.0 + 0.035 * (t * 2.8).sin();
                (pulse, 1.0)
            }
        };

        // 1. Subtle dimensional veil over the target pane so the portal glows.
        let veil_alpha = match burst {
            Some(p) => (1.0 - p).powf(1.5) * if self.is_light { 0.10 } else { 0.24 },
            None => if self.is_light { 0.12 } else { 0.28 },
        };
        if veil_alpha > 0.005 {
            window.paint_quad(fill(
                bounds,
                hsla(236.0 / 360.0, 0.58, if self.is_light { 0.16 } else { 0.05 }, veil_alpha),
            ));
        }

        // Helper to paint a centered circle (filled + optional glowing border).
        let paint_circle = |window: &mut Window,
                            radius: f32,
                            bg: Hsla,
                            border_w: f32,
                            border_col: Hsla| {
            if radius <= 0.5 {
                return;
            }
            let d = radius * 2.0;
            let rect = Bounds::new(point(px(cx - radius), px(cy - radius)), size(px(d), px(d)));
            window.paint_quad(quad(
                rect,
                Corners::all(px(radius)),
                bg,
                Edges::all(px(border_w)),
                border_col,
                BorderStyle::Solid,
            ));
        };

        // 2. Post-drop shockwave ring expanding outward as the file is swallowed.
        if let Some(p) = burst {
            let p = p.clamp(0.0, 1.0);
            let ease_out = 1.0 - (1.0 - p).powf(3.0);
            let wave_r1 = 22.0 + ease_out * 148.0;
            let wave_a1 = (1.0 - p).powf(1.6) * 0.85;
            paint_circle(
                window,
                wave_r1,
                hsla(0.0, 0.0, 0.0, 0.0),
                2.5 * (1.0 - p * 0.6),
                hsla(194.0 / 360.0, 0.98, 0.62, wave_a1),
            );
            let wave_r2 = 14.0 + ease_out * 102.0;
            let wave_a2 = (1.0 - p).powf(1.8) * 0.65;
            paint_circle(
                window,
                wave_r2,
                hsla(0.0, 0.0, 0.0, 0.0),
                1.6,
                hsla(266.0 / 360.0, 0.92, 0.68, wave_a2),
            );
        }

        if vortex_scale <= 0.03 || vortex_alpha <= 0.02 {
            return;
        }

        // 3. Concentric cosmic nebula aura rings around the portal.
        let aura_layers: &[(f32, f32, f32, f32, f32)] = &[
            // (radius, hue_deg, sat, light, alpha)
            (126.0, 262.0, 0.85, 0.56, 0.07),
            (98.0, 242.0, 0.88, 0.56, 0.11),
            (74.0, 212.0, 0.94, 0.54, 0.16),
            (52.0, 196.0, 0.98, 0.56, 0.22),
        ];
        for &(base_r, hue, sat, light, a) in aura_layers {
            let r = base_r * vortex_scale;
            paint_circle(
                window,
                r,
                hsla(hue / 360.0, sat, light, a * vortex_alpha),
                0.0,
                hsla(0.0, 0.0, 0.0, 0.0),
            );
        }

        // 4. Counter-rotating dimensional rune arcs (subtle outer sci-fi portal rings).
        let paint_arc = |window: &mut Window,
                         radius: f32,
                         start_angle: f32,
                         sweep: f32,
                         width: f32,
                         color: Hsla| {
            let steps = 18usize;
            let mut builder = PathBuilder::stroke(px(width));
            for i in 0..=steps {
                let f = i as f32 / steps as f32;
                let ang = start_angle + sweep * f;
                let pt = point(px(cx + ang.cos() * radius), px(cy + ang.sin() * radius));
                if i == 0 {
                    builder.move_to(pt);
                } else {
                    builder.line_to(pt);
                }
            }
            if let Ok(path) = builder.build() {
                window.paint_path(path, color);
            }
        };

        let outer_ring_r = 92.0 * vortex_scale;
        let outer_phase = t * 0.95;
        for k in 0..3 {
            let a0 = outer_phase + k as f32 * (TAU / 3.0);
            paint_arc(
                window,
                outer_ring_r,
                a0,
                PI * 0.38,
                1.4,
                hsla(264.0 / 360.0, 0.92, 0.72, 0.42 * vortex_alpha),
            );
        }

        let mid_ring_r = 66.0 * vortex_scale;
        let mid_phase = -t * 1.45;
        for k in 0..4 {
            let a0 = mid_phase + k as f32 * (TAU / 4.0);
            paint_arc(
                window,
                mid_ring_r,
                a0,
                PI * 0.28,
                1.6,
                hsla(194.0 / 360.0, 0.98, 0.65, 0.52 * vortex_alpha),
            );
        }

        // 5. Six logarithmic spiral vortex arms spiraling inward into the singularity.
        let arm_count = 6usize;
        let spin = t * 2.75;
        let r_outer = 112.0 * vortex_scale;
        let r_inner = 20.0 * vortex_scale;

        // Break each spiral arm into 3 color-graded bands (violet -> cyan -> ice-white)
        // for a luminous energy-stream look.
        let bands: &[(f32, f32, f32, Hsla)] = &[
            (
                0.00,
                0.38,
                1.6,
                hsla(268.0 / 360.0, 0.92, 0.66, 0.36 * vortex_alpha),
            ),
            (
                0.34,
                0.72,
                2.5,
                hsla(202.0 / 360.0, 0.98, 0.58, 0.72 * vortex_alpha),
            ),
            (
                0.68,
                1.00,
                2.1,
                hsla(186.0 / 360.0, 1.00, 0.84, 0.92 * vortex_alpha),
            ),
        ];

        for arm in 0..arm_count {
            let base_angle = (arm as f32 / arm_count as f32) * TAU - spin;
            // Alternate arm hues slightly for richer spacetime depth.
            let hue_shift = if arm % 2 == 0 { 0.0 } else { 22.0 / 360.0 };
            for &(u0, u1, stroke_w, mut col) in bands {
                col.h = (col.h + hue_shift) % 1.0;
                let steps = 14usize;
                let mut builder = PathBuilder::stroke(px(stroke_w));
                for i in 0..=steps {
                    let u = u0 + (u1 - u0) * (i as f32 / steps as f32);
                    let r = r_outer * (1.0 - u).powf(1.22) + r_inner * u;
                    // Twist increases tighter as we approach the singularity.
                    let angle = base_angle - u * 2.45 * PI;
                    let pt = point(px(cx + angle.cos() * r), px(cy + angle.sin() * r));
                    if i == 0 {
                        builder.move_to(pt);
                    } else {
                        builder.line_to(pt);
                    }
                }
                if let Ok(path) = builder.build() {
                    window.paint_path(path, col);
                }
            }
        }

        // 6. 24 stardust particles being pulled along spiral trajectories into the core.
        for i in 0..24usize {
            let fi = i as f32;
            let speed = 0.42 + (i % 5) as f32 * 0.11;
            let seed = (fi * 0.3719) % 1.0;
            let u = (t * speed + seed) % 1.0; // 0 = outer rim, 1 = swallowed into core
            let r = (128.0 * (1.0 - u).powf(1.35) + 16.0 * u) * vortex_scale;
            let angle = fi * (TAU / 24.0) * 2.0 - t * (1.6 + speed) - u * 3.1 * PI;
            let px_x = cx + angle.cos() * r;
            let px_y = cy + angle.sin() * r;

            // Fade in near rim, peak mid-flight, vanish at event horizon.
            let life_alpha = (u * 4.5).min(1.0) * ((1.0 - u) * 3.5).min(1.0);
            let dot_r = (1.6 + (1.0 - u) * 2.2) * vortex_scale;
            let dot_col = match i % 3 {
                0 => hsla(190.0 / 360.0, 1.0, 0.80, 0.90 * life_alpha * vortex_alpha),
                1 => hsla(268.0 / 360.0, 0.95, 0.76, 0.85 * life_alpha * vortex_alpha),
                _ => hsla(210.0 / 360.0, 1.0, 0.95, 0.92 * life_alpha * vortex_alpha),
            };
            let d = dot_r * 2.0;
            window.paint_quad(quad(
                Bounds::new(point(px(px_x - dot_r), px(px_y - dot_r)), size(px(d), px(d))),
                Corners::all(px(dot_r)),
                dot_col,
                Edges::all(px(0.0)),
                hsla(0.0, 0.0, 0.0, 0.0),
                BorderStyle::Solid,
            ));
        }

        // 7. Event Horizon Core (deep obsidian wormhole + luminous cyan-violet rim).
        let core_r = 28.0 * vortex_scale;
        paint_circle(
            window,
            core_r + 3.5 * vortex_scale,
            hsla(195.0 / 360.0, 1.0, 0.62, 0.28 * vortex_alpha),
            0.0,
            hsla(0.0, 0.0, 0.0, 0.0),
        );
        paint_circle(
            window,
            core_r,
            hsla(238.0 / 360.0, 0.62, 0.07, 0.94 * vortex_alpha),
            2.2,
            hsla(192.0 / 360.0, 1.0, 0.72, 0.95 * vortex_alpha),
        );
        // Inner accretion highlight ring
        let inner_ring_r = (18.5 + 1.5 * (t * 4.5).sin()) * vortex_scale;
        paint_circle(
            window,
            inner_ring_r,
            hsla(256.0 / 360.0, 0.75, 0.14, 0.65 * vortex_alpha),
            1.2,
            hsla(272.0 / 360.0, 0.95, 0.75, 0.75 * vortex_alpha),
        );

        // 8. Minimal luminous upload arrow inside the wormhole core (while hovering).
        if burst.is_none() {
            let bob = (t * 3.8).sin() * 2.0;
            let ay = cy + bob;
            let arrow_col = hsla(190.0 / 360.0, 1.0, 0.90, 0.96 * vortex_alpha);
            // Vertical shaft
            let mut shaft = PathBuilder::stroke(px(2.0));
            shaft.move_to(point(px(cx), px(ay + 6.5)));
            shaft.line_to(point(px(cx), px(ay - 6.0)));
            if let Ok(path) = shaft.build() {
                window.paint_path(path, arrow_col);
            }
            // Chevron head
            let mut head = PathBuilder::stroke(px(2.0));
            head.move_to(point(px(cx - 5.0), px(ay - 1.5)));
            head.line_to(point(px(cx), px(ay - 6.5)));
            head.line_to(point(px(cx + 5.0), px(ay - 1.5)));
            if let Ok(path) = head.build() {
                window.paint_path(path, arrow_col);
            }
        }
    }
}
