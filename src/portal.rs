use gpui::{
    hsla, point, px, quad, size, App, BorderStyle, Bounds, Corners, Edges, Element, ElementId,
    GlobalElementId, Hsla, InspectorElementId, LayoutId, PathBuilder, Pixels, Point, Style, Window,
};
use std::f32::consts::{PI, TAU};

/// Minimalist, precision-crafted Spacetime Portal / Vortex rendered at 60fps
/// via GPUI's GPU path & quad primitives.
///
/// Design principles:
/// - **Zero background dimming**: never washes out the crisp terminal canvas.
/// - **Theme-harmonious palette**: restrained macOS sky/cobalt blues and fine
///   hairlines (no harsh black hole or neon purple clip-art rings).
/// - **Silky high-resolution geometry**: 48-step tapered spiral filaments with
///   smooth alpha envelopes, delicate counter-rotating orbital arcs, and a few
///   calm inward-drifting micro-particles.
/// - **Clean post-drop ripple**: smooth inward collapse + crisp hairline wave.
pub struct PortalVortexElement {
    /// Local cursor position inside this overlay's bounds (falls back to center).
    pub cursor_local: Option<Point<Pixels>>,
    /// Continuous animation clock in seconds.
    pub time_secs: f32,
    /// `None` while hovering; `Some(0.0..=1.0)` during the ~380ms post-drop
    /// inward collapse + crisp expanding ripple.
    pub burst_progress: Option<f32>,
    /// Whether the app is using a light theme.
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

        let (local_x, local_y) = match self.cursor_local {
            Some(pt) => (
                f32::from(pt.x).clamp(56.0_f32.min(w * 0.5), (w - 56.0).max(w * 0.5)),
                f32::from(pt.y).clamp(56.0_f32.min(h * 0.5), (h - 56.0).max(h * 0.5)),
            ),
            None => (w * 0.5, h * 0.5),
        };
        let cx = ox + local_x;
        let cy = oy + local_y;

        let t = self.time_secs;
        let burst = self.burst_progress;

        let (vortex_scale, vortex_alpha) = match burst {
            Some(p) => {
                let p = p.clamp(0.0, 1.0);
                ((1.0 - p).powf(1.8), (1.0 - p).powf(1.4))
            }
            None => {
                let breathe = 1.0 + 0.02 * (t * 2.1).sin();
                (breathe, 1.0)
            }
        };

        // Restrained macOS / Linear blue-cyan palette tuned per theme.
        let primary_hue = 211.0 / 360.0; // Apple system blue (#007aff family)
        let secondary_hue = 198.0 / 360.0; // Glacial sky-cyan
        let (sat, lum_hi, lum_lo) = if self.is_light {
            (0.92, 0.52, 0.44)
        } else {
            (0.92, 0.68, 0.58)
        };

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

        // 1. Subtle pane-wide perimeter hairline + traveling light shimmer
        // (keeps the terminal background 100% pure white/dark — zero grey wash).
        if burst.is_none() {
            let inset = 1.0_f32;
            let frame = Bounds::new(
                point(px(ox + inset), px(oy + inset)),
                size(px((w - inset * 2.0).max(1.0)), px((h - inset * 2.0).max(1.0))),
            );
            let frame_alpha = (0.14 + 0.06 * (t * 2.0).sin()) * vortex_alpha;
            window.paint_quad(quad(
                frame,
                Corners::all(px(6.0)),
                hsla(0.0, 0.0, 0.0, 0.0),
                Edges::all(px(1.2)),
                hsla(primary_hue, sat, lum_hi, frame_alpha),
                BorderStyle::Solid,
            ));

            // Two opposite delicate luminous streaks gliding along the pane perimeter.
            let pw = (w - 4.0).max(1.0);
            let ph = (h - 4.0).max(1.0);
            let perim = 2.0 * (pw + ph);
            let perim_pt = |d: f32| -> Point<Pixels> {
                let d = d.rem_euclid(perim);
                if d < pw {
                    point(px(ox + 2.0 + d), px(oy + 2.0))
                } else if d < pw + ph {
                    point(px(ox + 2.0 + pw), px(oy + 2.0 + (d - pw)))
                } else if d < 2.0 * pw + ph {
                    point(px(ox + 2.0 + pw - (d - pw - ph)), px(oy + 2.0 + ph))
                } else {
                    point(px(ox + 2.0), px(oy + 2.0 + ph - (d - 2.0 * pw - ph)))
                }
            };
            let streak_len = (perim * 0.09).clamp(64.0, 140.0);
            let head_base = (t * 220.0) % perim;
            for k in 0..2 {
                let start_d = head_base + k as f32 * (perim * 0.5);
                let segs = 10usize;
                for s in 0..segs {
                    let f0 = s as f32 / segs as f32;
                    let f1 = (s + 1) as f32 / segs as f32;
                    let env = ((0.5 * (f0 + f1)) * PI).sin();
                    let mut b = PathBuilder::stroke(px(1.8));
                    b.move_to(perim_pt(start_d + f0 * streak_len));
                    b.line_to(perim_pt(start_d + f1 * streak_len));
                    if let Ok(path) = b.build() {
                        window.paint_path(
                            path,
                            hsla(secondary_hue, sat, lum_hi, 0.42 * env * vortex_alpha),
                        );
                    }
                }
            }
        }

        // 2. Post-drop crisp expanding spatial ripple (AirDrop-inspired).
        if let Some(p) = burst {
            let p = p.clamp(0.0, 1.0);
            let ease = 1.0 - (1.0 - p).powf(3.0);
            let r1 = 24.0 + ease * 116.0;
            let a1 = (1.0 - p).powf(1.7) * 0.55;
            paint_circle(
                window,
                r1,
                hsla(0.0, 0.0, 0.0, 0.0),
                1.5 * (1.0 - p * 0.5),
                hsla(primary_hue, sat, lum_hi, a1),
            );
            let r2 = 16.0 + ease * 72.0;
            let a2 = (1.0 - p).powf(2.0) * 0.35;
            paint_circle(
                window,
                r2,
                hsla(0.0, 0.0, 0.0, 0.0),
                1.0,
                hsla(secondary_hue, sat, lum_hi, a2),
            );
        }

        if vortex_scale <= 0.04 || vortex_alpha <= 0.02 {
            return;
        }

        // 2. Ultra-soft feathered radial glow (10 feather steps, no hard edges).
        for step in 0..10usize {
            let f = step as f32 / 9.0; // 0 = outer, 1 = inner
            let r = (84.0 - f * 56.0) * vortex_scale;
            let a = (0.011 + f * 0.012) * vortex_alpha;
            paint_circle(
                window,
                r,
                hsla(primary_hue, 0.85, if self.is_light { 0.56 } else { 0.58 }, a),
                0.0,
                hsla(0.0, 0.0, 0.0, 0.0),
            );
        }

        // Helper for buttery-smooth circular arcs.
        let paint_arc = |window: &mut Window,
                         radius: f32,
                         start_angle: f32,
                         sweep: f32,
                         width: f32,
                         color: Hsla| {
            let steps = 32usize;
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

        // 3. Delicate counter-rotating precision hairline orbital rings.
        // Outer subtle guide ring
        let outer_r = 74.0 * vortex_scale;
        paint_circle(
            window,
            outer_r,
            hsla(0.0, 0.0, 0.0, 0.0),
            0.8,
            hsla(primary_hue, 0.60, lum_hi, 0.12 * vortex_alpha),
        );
        // Rotating outer arcs (clockwise, calm)
        let phase_outer = t * 0.75;
        for k in 0..3 {
            let a0 = phase_outer + k as f32 * (TAU / 3.0);
            paint_arc(
                window,
                outer_r,
                a0,
                PI * 0.26,
                1.1,
                hsla(primary_hue, sat, lum_hi, 0.30 * vortex_alpha),
            );
        }

        // Mid counter-rotating arcs (counter-clockwise)
        let mid_r = 52.0 * vortex_scale;
        let phase_mid = -t * 1.25;
        for k in 0..3 {
            let a0 = phase_mid + k as f32 * (TAU / 3.0);
            paint_arc(
                window,
                mid_r,
                a0,
                PI * 0.34,
                1.2,
                hsla(secondary_hue, sat, lum_hi, 0.42 * vortex_alpha),
            );
        }

        // 4. Four silky, fine-hairline logarithmic spiral filaments pulling inward.
        // Rendered in 12 tapered micro-segments per arm so opacity fades cleanly
        // to 0 at both ends (no abrupt cutoffs, no chunky polygon joints).
        let arm_count = 4usize;
        let spin = t * 1.85;
        let r_outer = 80.0 * vortex_scale;
        let r_inner = 20.0 * vortex_scale;
        let segs_per_arm = 12usize;
        let sub_steps = 4usize;

        for arm in 0..arm_count {
            let base_angle = (arm as f32 / arm_count as f32) * TAU - spin;
            let arm_hue = if arm % 2 == 0 {
                primary_hue
            } else {
                secondary_hue
            };
            for s in 0..segs_per_arm {
                let u0 = s as f32 / segs_per_arm as f32;
                let u1 = (s + 1) as f32 / segs_per_arm as f32;
                let u_mid = 0.5 * (u0 + u1);
                // Smooth bell-curve opacity: 0 at outer edge -> peak near inner -> 0 at core
                let env = (u_mid * PI).sin().powf(0.85);
                let alpha = (0.08 + 0.46 * env) * vortex_alpha;
                let stroke_w = 0.85 + 0.55 * env;
                let lum = lum_lo + (lum_hi - lum_lo) * u_mid;

                let mut builder = PathBuilder::stroke(px(stroke_w));
                for j in 0..=sub_steps {
                    let u = u0 + (u1 - u0) * (j as f32 / sub_steps as f32);
                    let r = r_outer * (1.0 - u).powf(1.18) + r_inner * u;
                    let angle = base_angle - u * 1.95 * PI;
                    let pt = point(px(cx + angle.cos() * r), px(cy + angle.sin() * r));
                    if j == 0 {
                        builder.move_to(pt);
                    } else {
                        builder.line_to(pt);
                    }
                }
                if let Ok(path) = builder.build() {
                    window.paint_path(path, hsla(arm_hue, sat, lum, alpha));
                }
            }
        }

        // 5. Ten calm micro-particles gliding inward along the vortex lanes.
        for i in 0..10usize {
            let fi = i as f32;
            let speed = 0.32 + (i % 3) as f32 * 0.08;
            let seed = (fi * 0.4137) % 1.0;
            let u = (t * speed + seed) % 1.0;
            let r = (84.0 * (1.0 - u).powf(1.25) + 18.0 * u) * vortex_scale;
            let angle = fi * (TAU / 10.0) - t * 1.35 - u * 2.2 * PI;
            let px_x = cx + angle.cos() * r;
            let px_y = cy + angle.sin() * r;

            let life = (u * PI).sin();
            let dot_r = (1.1 + (1.0 - u) * 0.9) * vortex_scale;
            let col = hsla(
                if i % 2 == 0 { primary_hue } else { secondary_hue },
                sat,
                lum_hi,
                0.62 * life * vortex_alpha,
            );
            let d = dot_r * 2.0;
            window.paint_quad(quad(
                Bounds::new(point(px(px_x - dot_r), px(px_y - dot_r)), size(px(d), px(d))),
                Corners::all(px(dot_r)),
                col,
                Edges::all(px(0.0)),
                hsla(0.0, 0.0, 0.0, 0.0),
                BorderStyle::Solid,
            ));
        }

        // 6. Refined frosted glass portal lens at center (harmonious with theme).
        let core_r = 22.0 * vortex_scale;
        let core_bg = if self.is_light {
            hsla(210.0 / 360.0, 0.50, 0.99, 0.88 * vortex_alpha)
        } else {
            hsla(222.0 / 360.0, 0.35, 0.12, 0.86 * vortex_alpha)
        };
        paint_circle(
            window,
            core_r,
            core_bg,
            1.25,
            hsla(primary_hue, sat, lum_hi, 0.55 * vortex_alpha),
        );

        // Subtle inner pulsing ring inside the lens
        let inner_r = (14.5 + 1.0 * (t * 3.2).sin()) * vortex_scale;
        paint_circle(
            window,
            inner_r,
            hsla(primary_hue, 0.85, lum_hi, 0.07 * vortex_alpha),
            0.8,
            hsla(secondary_hue, sat, lum_hi, 0.28 * vortex_alpha),
        );
    }
}
