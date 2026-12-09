//! Parasolid X_T / X_B to STEP (AP214) converter for the mould estimator.
//!
//! The free `parasolid-core` parser maps the transmit file into a typed B-Rep
//! (bodies, faces, loops, edges, curves, surfaces). This crate writes that
//! B-Rep out as a STEP file, which the estimator's existing OpenCASCADE reader
//! then meshes exactly like any other STEP upload.
//!
//! Exact geometry is written for planes, cylinders, cones, spheres, tori,
//! NURBS, swept, spun and offset surfaces and for lines, circles, ellipses and
//! NURBS curves. Curves that Parasolid stores only implicitly (surface
//! intersections) are rebuilt as smooth cubic curves through the points the
//! file stores along them, and rolling-ball fillets are rebuilt as a pipe of
//! the fillet radius around their spine. Parasolid works in metres; the STEP
//! file is written in millimetres.

use parasolid_core::brep::{
    map_xb_brep, map_xt_brep, AttributeField, AttributeOwner, BodyKind, BrepModel, CurveKind,
    InstancePart, NurbsCurve, NurbsSurface, Sense, SurfaceKind, Vector3,
};
use parasolid_core::{
    inspect_xb, inspect_xt, parse_xb, parse_xt, BuiltinProfileRegistry, DocumentLimits,
    InspectionLimits, SchemaKey,
};
use std::collections::HashMap;
use std::fmt::Write as _;

/// Parasolid model units are metres; STEP output is millimetres.
const UNIT: f64 = 1000.0;

// ---------------------------------------------------------------- small vector maths

type V = [f64; 3];
fn v(p: Vector3) -> V {
    [p.x, p.y, p.z]
}
fn add(a: V, b: V) -> V {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}
fn sub(a: V, b: V) -> V {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn mul(a: V, s: f64) -> V {
    [a[0] * s, a[1] * s, a[2] * s]
}
fn dot(a: V, b: V) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn cross(a: V, b: V) -> V {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}
fn len(a: V) -> f64 {
    dot(a, a).sqrt()
}
fn unit(a: V) -> V {
    let l = len(a);
    if l > 1e-300 {
        mul(a, 1.0 / l)
    } else {
        [0.0, 0.0, 1.0]
    }
}
fn dist(a: V, b: V) -> f64 {
    len(sub(a, b))
}
fn any_perp(a: V) -> V {
    let t = if a[0].abs() < 0.9 { [1.0, 0.0, 0.0] } else { [0.0, 1.0, 0.0] };
    unit(cross(a, t))
}
/// `x` made perpendicular to `z` (falls back to any perpendicular).
fn ortho(z: V, x: V) -> V {
    let z = unit(z);
    let p = sub(x, mul(z, dot(x, z)));
    if len(p) < 1e-9 {
        any_perp(z)
    } else {
        unit(p)
    }
}

/// Affine placement of a body occurrence: p' = (R p + t) * s, then metres -> mm.
#[derive(Clone, Copy)]
struct Place {
    r: [[f64; 3]; 3],
    t: V,
    s: f64,
}
impl Place {
    fn identity() -> Self {
        Place { r: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]], t: [0.0; 3], s: 1.0 }
    }
    fn rot(&self, p: V) -> V {
        [dot(self.r[0], p), dot(self.r[1], p), dot(self.r[2], p)]
    }
    fn point(&self, p: V) -> V {
        mul(add(self.rot(p), self.t), self.s * UNIT)
    }
    fn dir(&self, d: V) -> V {
        unit(self.rot(d))
    }
    /// Uniform length scale (metres -> mm included).
    fn length(&self) -> f64 {
        let r = &self.r;
        let det = r[0][0] * (r[1][1] * r[2][2] - r[1][2] * r[2][1])
            - r[0][1] * (r[1][0] * r[2][2] - r[1][2] * r[2][0])
            + r[0][2] * (r[1][0] * r[2][1] - r[1][1] * r[2][0]);
        det.abs().cbrt() * self.s.abs() * UNIT
    }
    /// `inner` applied first, then `self`.
    fn then(&self, inner: &Place) -> Place {
        // self(inner(p)) = ((R1((R2 p + t2) s2) + t1) s1)
        //                = (R1 R2 p + R1 t2 + t1/s2) s1 s2
        let mut r = [[0.0; 3]; 3];
        for i in 0..3 {
            for j in 0..3 {
                r[i][j] = (0..3).map(|k| self.r[i][k] * inner.r[k][j]).sum();
            }
        }
        let s2 = if inner.s.abs() > 1e-300 { inner.s } else { 1.0 };
        let t = add(self.rot(inner.t), mul(self.t, 1.0 / s2));
        Place { r, t, s: self.s * s2 }
    }
}

// ---------------------------------------------------------------- NURBS evaluation

/// Expanded knot vector from distinct knots and multiplicities.
fn expand_knots(knots: &[f64], mults: &[u16]) -> Vec<f64> {
    let mut out = Vec::new();
    for (k, m) in knots.iter().zip(mults) {
        for _ in 0..*m {
            out.push(*k);
        }
    }
    out
}

/// De Boor evaluation of a (homogeneous) NURBS curve with `dim` coordinates per pole.
fn eval_nurbs(deg: usize, knots: &[f64], poles: &[Vec<f64>], t: f64) -> Vec<f64> {
    let n = poles.len();
    let dim = poles.first().map_or(0, Vec::len);
    if n == 0 {
        return vec![0.0; dim];
    }
    if knots.len() < n + deg + 1 || deg == 0 {
        return poles[0].clone();
    }
    let lo = knots[deg];
    let hi = knots[n];
    let t = t.clamp(lo, hi);
    let mut k = deg;
    while k + 1 < n && knots[k + 1] <= t {
        k += 1;
    }
    let mut d: Vec<Vec<f64>> = (0..=deg).map(|j| poles[j + k - deg].clone()).collect();
    for r in 1..=deg {
        for j in (r..=deg).rev() {
            let i = j + k - deg;
            let den = knots[i + deg - r + 1] - knots[i];
            let a = if den.abs() > 1e-300 { (t - knots[i]) / den } else { 0.0 };
            for c in 0..dim {
                d[j][c] = (1.0 - a) * d[j - 1][c] + a * d[j][c];
            }
        }
    }
    d[deg].clone()
}

fn nurbs_curve_points(c: &NurbsCurve, samples: usize) -> Vec<V> {
    let knots = expand_knots(&c.knots, &c.knot_multiplicities);
    let deg = c.degree as usize;
    let n = c.control_vertices.len();
    if n == 0 || knots.len() < n + deg + 1 {
        return Vec::new();
    }
    let (lo, hi) = (knots[deg], knots[n]);
    (0..=samples)
        .map(|i| {
            let t = lo + (hi - lo) * i as f64 / samples as f64;
            let p = eval_nurbs(deg, &knots, &c.control_vertices, t);
            if c.rational && p.len() >= 4 && p[3].abs() > 1e-300 {
                [p[0] / p[3], p[1] / p[3], p[2] / p[3]]
            } else {
                [p[0], *p.get(1).unwrap_or(&0.0), *p.get(2).unwrap_or(&0.0)]
            }
        })
        .collect()
}

// ---------------------------------------------------------------- STEP text helpers

fn real(x: f64) -> String {
    if !x.is_finite() {
        return "0.".into();
    }
    let s = format!("{x:?}");
    if let Some((m, e)) = s.split_once('e') {
        let m = if m.contains('.') { m.to_string() } else { format!("{m}.") };
        format!("{m}E{e}")
    } else if s.contains('.') {
        s
    } else {
        format!("{s}.")
    }
}

fn text(s: &str) -> String {
    let mut out = String::from("'");
    for ch in s.chars() {
        match ch {
            '\'' => out.push_str("''"),
            '\\' => out.push_str("\\\\"),
            c if (' '..='~').contains(&c) => out.push(c),
            c => {
                let mut buf = [0u16; 2];
                out.push_str("\\X2\\");
                for u in c.encode_utf16(&mut buf) {
                    let _ = write!(out, "{:04X}", u);
                }
                out.push_str("\\X0\\");
            }
        }
    }
    out.push('\'');
    out
}

fn bool_(b: bool) -> &'static str {
    if b {
        ".T."
    } else {
        ".F."
    }
}

fn list<T: std::fmt::Display>(items: impl IntoIterator<Item = T>) -> String {
    let v: Vec<String> = items.into_iter().map(|x| x.to_string()).collect();
    format!("({})", v.join(","))
}
fn refs(ids: &[usize]) -> String {
    list(ids.iter().map(|i| format!("#{i}")))
}
fn reals(xs: &[f64]) -> String {
    list(xs.iter().map(|x| real(*x)))
}

// ---------------------------------------------------------------- the writer

struct Writer<'m> {
    m: &'m BrepModel,
    out: String,
    next: usize,
    face_ix: HashMap<u32, usize>,
    loop_ix: HashMap<u32, usize>,
    fin_ix: HashMap<u32, usize>,
    edge_ix: HashMap<u32, usize>,
    vert_ix: HashMap<u32, usize>,
    point_ix: HashMap<u32, usize>,
    curve_ix: HashMap<u32, usize>,
    surf_ix: HashMap<u32, usize>,
    // per occurrence caches
    place: Place,
    c_curve: HashMap<u32, Option<usize>>,
    c_surf: HashMap<u32, Option<usize>>,
    c_vert: HashMap<u32, usize>,
    c_edge: HashMap<u32, Option<usize>>,
    ring_vert: HashMap<u32, usize>,
    ring_dirs: HashMap<u32, (Sense, bool)>,
    seam_hint: Option<(V, V, V)>,
    split_ring: HashMap<u32, usize>,
    pub skipped_faces: usize,
    pub written_faces: usize,
}

impl<'m> Writer<'m> {
    fn new(m: &'m BrepModel) -> Self {
        fn ix<T>(items: &[T], id: impl Fn(&T) -> u32) -> HashMap<u32, usize> {
            items.iter().enumerate().map(|(i, x)| (id(x), i)).collect()
        }
        Writer {
            m,
            out: String::new(),
            next: 1,
            face_ix: ix(&m.faces, |x| x.id),
            loop_ix: ix(&m.loops, |x| x.id),
            fin_ix: ix(&m.half_edges, |x| x.id),
            edge_ix: ix(&m.edges, |x| x.id),
            vert_ix: ix(&m.vertices, |x| x.id),
            point_ix: ix(&m.points, |x| x.id),
            curve_ix: ix(&m.curves, |x| x.id),
            surf_ix: ix(&m.surfaces, |x| x.id),
            place: Place::identity(),
            c_curve: HashMap::new(),
            c_surf: HashMap::new(),
            c_vert: HashMap::new(),
            c_edge: HashMap::new(),
            ring_vert: HashMap::new(),
            ring_dirs: HashMap::new(),
            seam_hint: None,
            split_ring: HashMap::new(),
            skipped_faces: 0,
            written_faces: 0,
        }
    }

    fn e(&mut self, body: impl AsRef<str>) -> usize {
        let id = self.next;
        self.next += 1;
        let _ = writeln!(self.out, "#{id}={};", body.as_ref());
        id
    }

    // ----- geometry primitives (already placed values)
    fn cpt(&mut self, p: V) -> usize {
        self.e(format!("CARTESIAN_POINT('',({},{},{}))", real(p[0]), real(p[1]), real(p[2])))
    }
    fn cdir(&mut self, d: V) -> usize {
        let d = unit(d);
        self.e(format!("DIRECTION('',({},{},{}))", real(d[0]), real(d[1]), real(d[2])))
    }
    /// Axis placement from model-space origin/axis/x-direction.
    fn axis2(&mut self, o: V, z: V, x: V) -> usize {
        let po = self.place.point(o);
        let pz = self.place.dir(z);
        let px = ortho(pz, self.place.dir(x));
        let a = self.cpt(po);
        let b = self.cdir(pz);
        let c = self.cdir(px);
        self.e(format!("AXIS2_PLACEMENT_3D('',#{a},#{b},#{c})"))
    }

    // ----- curves
    fn curve(&mut self, id: u32) -> Option<usize> {
        if let Some(c) = self.c_curve.get(&id) {
            return *c;
        }
        self.c_curve.insert(id, None); // guards against reference cycles
        let r = self.curve_uncached(id, 0);
        self.c_curve.insert(id, r);
        r
    }

    fn curve_uncached(&mut self, id: u32, depth: usize) -> Option<usize> {
        if depth > 8 {
            return None;
        }
        let m = self.m;
        let c = &m.curves[*self.curve_ix.get(&id)?];
        let len = self.place.length();
        match &c.kind {
            CurveKind::Line { point, direction } => {
                let p = self.place.point(v(*point));
                let p = self.cpt(p);
                let d = self.place.dir(v(*direction));
                let d = self.cdir(d);
                let vec = self.e(format!("VECTOR('',#{d},1.)"));
                Some(self.e(format!("LINE('',#{p},#{vec})")))
            }
            CurveKind::Circle { center, normal, x_axis, radius } => {
                let a = self.axis2(v(*center), v(*normal), v(*x_axis));
                Some(self.e(format!("CIRCLE('',#{a},{})", real(radius * len))))
            }
            CurveKind::Ellipse { center, normal, x_axis, major_radius, minor_radius } => {
                let a = self.axis2(v(*center), v(*normal), v(*x_axis));
                Some(self.e(format!(
                    "ELLIPSE('',#{a},{},{})",
                    real(major_radius * len),
                    real(minor_radius * len)
                )))
            }
            CurveKind::Trimmed { basis_curve, .. } => {
                let b = *basis_curve;
                if let Some(c) = self.c_curve.get(&b) {
                    return *c;
                }
                let r = self.curve_uncached(b, depth + 1);
                self.c_curve.insert(b, r);
                r
            }
            CurveKind::Nurbs(n) => self.nurbs_curve(n),
            CurveKind::Intersection { .. } => {
                let pts = self.intersection_points(id);
                let pts: Vec<V> = pts.into_iter().map(|p| self.place.point(p)).collect();
                self.smooth_curve(&pts)
            }
            CurveKind::SurfaceParametric { original_curve, surface, parameter_curve, .. } => {
                if let Some(o) = original_curve {
                    let o = *o;
                    if let Some(r) = self.curve_uncached(o, depth + 1) {
                        return Some(r);
                    }
                }
                let pts = self.sp_curve_points(*surface, *parameter_curve)?;
                let pts: Vec<V> = pts.into_iter().map(|p| self.place.point(p)).collect();
                self.smooth_curve(&pts)
            }
            _ => None,
        }
    }


    /// Closest point on a surface and the surface's natural normal there,
    /// for analytic surfaces and offsets of them.
    fn closest(&self, sid: u32, p: V, depth: usize) -> Option<(V, V)> {
        if depth > 4 {
            return None;
        }
        let s = &self.m.surfaces[*self.surf_ix.get(&sid)?];
        match &s.kind {
            SurfaceKind::Offset { basis_surface, offset } => {
                let (q, n) = self.closest(*basis_surface, p, depth + 1)?;
                let b = &self.m.surfaces[*self.surf_ix.get(basis_surface)?];
                let sign = if b.sense == Sense::Negative { -1.0 } else { 1.0 };
                Some((add(q, mul(n, sign * offset)), n))
            }
            k => closest_on(k, p),
        }
    }

    /// Points along an intersection curve: the stored chart, densified by
    /// projecting extra points onto both surfaces where they are analytic.
    fn intersection_points(&self, cid: u32) -> Vec<V> {
        let Some(&ci) = self.curve_ix.get(&cid) else { return Vec::new() };
        let CurveKind::Intersection { surfaces, chart_points, start_points, end_points, .. } = &self.m.curves[ci].kind else {
            return Vec::new();
        };
        let mut pts: Vec<V> = Vec::new();
        if let Some(p) = start_points.last() {
            pts.push(v(*p));
        }
        pts.extend(chart_points.iter().map(|p| v(*p)));
        if let Some(p) = end_points.last() {
            pts.push(v(*p));
        }
        let pts = dedupe(&pts, 1e-9);
        let (a, b) = (surfaces[0], surfaces[1]);
        let probe = pts.first().copied().unwrap_or([0.0; 3]);
        if pts.len() < 2 || self.closest(a, probe, 0).is_none() || self.closest(b, probe, 0).is_none() {
            return pts;
        }
        let project = |mut q: V| -> Option<V> {
            for _ in 0..40 {
                let (qa, _) = self.closest(a, q, 0)?;
                let (qb, _) = self.closest(b, qa, 0)?;
                let moved = dist(qb, q);
                q = mul(add(qa, qb), 0.5);
                if moved < 1e-10 {
                    break;
                }
            }
            Some(q)
        };
        let mut out = vec![pts[0]];
        for w in pts.windows(2) {
            let n = 6;
            for k in 1..n {
                let t = k as f64 / n as f64;
                let guess = add(mul(w[0], 1.0 - t), mul(w[1], t));
                match project(guess) {
                    Some(q) if dist(q, guess) < 0.5 * dist(w[0], w[1]) + 1e-6 => out.push(q),
                    _ => {}
                }
            }
            out.push(w[1]);
        }
        out
    }

    /// Points along a curve stored in a surface's parameter space, where the
    /// surface parameterisation is known.
    fn sp_curve_points(&self, surface: u32, pcurve: u32) -> Option<Vec<V>> {
        let m = self.m;
        let s = &m.surfaces[*self.surf_ix.get(&surface)?];
        let pc = &m.curves[*self.curve_ix.get(&pcurve)?];
        let CurveKind::Nurbs(n) = &pc.kind else { return None };
        let knots = expand_knots(&n.knots, &n.knot_multiplicities);
        let deg = n.degree as usize;
        let cnt = n.control_vertices.len();
        if cnt == 0 || knots.len() < cnt + deg + 1 {
            return None;
        }
        let (lo, hi) = (knots[deg], knots[cnt]);
        let samples = (cnt * 4).clamp(8, 200);
        let mut out = Vec::new();
        for i in 0..=samples {
            let t = lo + (hi - lo) * i as f64 / samples as f64;
            let p = eval_nurbs(deg, &knots, &n.control_vertices, t);
            let (u, w) = if n.rational && p.len() >= 3 && p[2].abs() > 1e-300 {
                (p[0] / p[2], p[1] / p[2])
            } else {
                (p[0], *p.get(1).unwrap_or(&0.0))
            };
            out.push(eval_surface(&s.kind, u, w)?);
        }
        Some(out)
    }

    fn nurbs_curve(&mut self, n: &NurbsCurve) -> Option<usize> {
        let dim = n.vertex_dimension as usize;
        if !(dim == 3 || dim == 4) || n.control_vertices.is_empty() {
            return None;
        }
        let rational = n.rational && dim == 4;
        let mut pts = Vec::new();
        let mut w = Vec::new();
        for cv in &n.control_vertices {
            let wt = if rational { cv[3] } else { 1.0 };
            let p = [cv[0] / wt, cv[1] / wt, cv[2] / wt];
            let pp = self.place.point(p);
            pts.push(self.cpt(pp));
            w.push(wt);
        }
        let deg = n.degree;
        let mults = list(n.knot_multiplicities.iter());
        let knots = reals(&n.knots);
        if rational {
            Some(self.e(format!(
                "(BOUNDED_CURVE() B_SPLINE_CURVE({deg},{},.UNSPECIFIED.,.F.,.F.) B_SPLINE_CURVE_WITH_KNOTS({mults},{knots},.UNSPECIFIED.) CURVE() GEOMETRIC_REPRESENTATION_ITEM() RATIONAL_B_SPLINE_CURVE({}) REPRESENTATION_ITEM(''))",
                refs(&pts),
                reals(&w)
            )))
        } else {
            Some(self.e(format!(
                "B_SPLINE_CURVE_WITH_KNOTS('',{deg},{},.UNSPECIFIED.,.F.,.F.,{mults},{knots},.UNSPECIFIED.)",
                refs(&pts)
            )))
        }
    }

    /// C1 cubic B-spline through already-placed points (Catmull-Rom tangents,
    /// chord-length parameters).
    fn smooth_curve(&mut self, pts: &[V]) -> Option<usize> {
        let (poles, mults, knots) = cubic_through(pts)?;
        let ids: Vec<usize> = poles.iter().map(|p| self.cpt(*p)).collect();
        Some(self.e(format!(
            "B_SPLINE_CURVE_WITH_KNOTS('',3,{},.UNSPECIFIED.,.F.,.F.,{},{},.UNSPECIFIED.)",
            refs(&ids),
            list(mults.iter()),
            reals(&knots)
        )))
    }

    /// A point on the curve, used to give a ring edge (a closed edge stored
    /// without vertices) the vertex STEP needs.
    fn curve_start(&self, id: u32, depth: usize) -> Option<V> {
        if depth > 8 {
            return None;
        }
        let c = &self.m.curves[*self.curve_ix.get(&id)?];
        match &c.kind {
            CurveKind::Line { point, .. } => Some(v(*point)),
            CurveKind::Circle { center, normal, x_axis, radius } => {
                Some(add(v(*center), mul(ortho(v(*normal), v(*x_axis)), *radius)))
            }
            CurveKind::Ellipse { center, normal, x_axis, major_radius, .. } => {
                Some(add(v(*center), mul(ortho(v(*normal), v(*x_axis)), *major_radius)))
            }
            CurveKind::Trimmed { start_point, .. } => Some(v(*start_point)),
            CurveKind::Nurbs(n) => nurbs_curve_points(n, 1).first().copied(),
            CurveKind::Intersection { chart_points, start_points, .. } => start_points
                .last()
                .or(chart_points.first())
                .map(|p| v(*p)),
            CurveKind::SurfaceParametric { original_curve, surface, parameter_curve, .. } => {
                if let Some(o) = original_curve {
                    if let Some(p) = self.curve_start(*o, depth + 1) {
                        return Some(p);
                    }
                }
                self.sp_curve_points(*surface, *parameter_curve)?.first().copied()
            }
            _ => None,
        }
    }

    // ----- surfaces
    fn surface(&mut self, id: u32) -> Option<usize> {
        if let Some(s) = self.c_surf.get(&id) {
            return *s;
        }
        self.c_surf.insert(id, None);
        let r = self.surface_uncached(id);
        self.c_surf.insert(id, r);
        r
    }

    fn surface_uncached(&mut self, id: u32) -> Option<usize> {
        let m = self.m;
        let s = &m.surfaces[*self.surf_ix.get(&id)?];
        let len = self.place.length();
        match &s.kind {
            SurfaceKind::Plane { point, normal, x_axis } => {
                let a = self.axis2(v(*point), v(*normal), v(*x_axis));
                Some(self.e(format!("PLANE('',#{a})")))
            }
            SurfaceKind::Cylinder { point, axis, radius, x_axis } => {
                let a = self.axis2(v(*point), v(*axis), v(*x_axis));
                Some(self.e(format!("CYLINDRICAL_SURFACE('',#{a},{})", real(radius * len))))
            }
            SurfaceKind::Cone { point, axis, radius, sin_half_angle, cos_half_angle, x_axis } => {
                let mut ang = sin_half_angle.atan2(*cos_half_angle);
                let mut ax = v(*axis);
                if ang < 0.0 {
                    ang = -ang;
                    ax = mul(ax, -1.0);
                }
                if ang > std::f64::consts::FRAC_PI_2 {
                    ang = std::f64::consts::PI - ang;
                    ax = mul(ax, -1.0);
                }
                let a = self.axis2(v(*point), ax, v(*x_axis));
                Some(self.e(format!(
                    "CONICAL_SURFACE('',#{a},{},{})",
                    real(radius.abs() * len),
                    real(ang)
                )))
            }
            SurfaceKind::Sphere { center, radius, axis, x_axis } => {
                let a = self.axis2(v(*center), v(*axis), v(*x_axis));
                Some(self.e(format!("SPHERICAL_SURFACE('',#{a},{})", real(radius * len))))
            }
            SurfaceKind::Torus { center, axis, major_radius, minor_radius, x_axis } => {
                if *major_radius <= 0.0 {
                    return self.lemon_torus(v(*center), v(*axis), v(*x_axis), *major_radius, *minor_radius);
                }
                let a = self.axis2(v(*center), v(*axis), v(*x_axis));
                Some(self.e(format!(
                    "TOROIDAL_SURFACE('',#{a},{},{})",
                    real(major_radius * len),
                    real(minor_radius * len)
                )))
            }
            SurfaceKind::Nurbs(n) => self.nurbs_surface(n),
            SurfaceKind::Swept { section, direction } => {
                let c = self.curve(*section)?;
                let d = self.place.dir(v(*direction));
                let d = self.cdir(d);
                let vec = self.e(format!("VECTOR('',#{d},1.)"));
                Some(self.e(format!("SURFACE_OF_LINEAR_EXTRUSION('',#{c},#{vec})")))
            }
            SurfaceKind::Spun { profile, base, axis, .. } => {
                let c = self.curve(*profile)?;
                let b = self.place.point(v(*base));
                let b = self.cpt(b);
                // XT parameterises by profile then angle; the STEP/OCCT surface
                // of revolution puts the angle first, which flips the normal.
                // Reversing the axis restores the source normal.
                let d = self.place.dir(mul(v(*axis), -1.0));
                let d = self.cdir(d);
                let ax = self.e(format!("AXIS1_PLACEMENT('',#{b},#{d})"));
                Some(self.e(format!("SURFACE_OF_REVOLUTION('',#{c},#{ax})")))
            }
            SurfaceKind::Offset { basis_surface, offset } => {
                let sign = match m.surfaces.get(*self.surf_ix.get(basis_surface)?).map(|b| b.sense) {
                    Some(Sense::Negative) => -1.0,
                    _ => 1.0,
                };
                let b = self.surface(*basis_surface)?;
                Some(self.e(format!(
                    "OFFSET_SURFACE('',#{b},{},.F.)",
                    real(sign * offset * len)
                )))
            }
            SurfaceKind::BlendedEdge { spine_curve, ranges, .. } => {
                let r = ranges[0].abs().max(ranges[1].abs());
                if !(r.is_finite() && r > 0.0) {
                    return None;
                }
                self.blend_surface(*spine_curve, r)
            }
            _ => None,
        }
    }


    /// A "lemon" torus (negative major radius): the part of the tube circle
    /// on the far side of the axis, revolved about the axis.
    fn lemon_torus(&mut self, c: V, axis: V, x_axis: V, major: f64, minor: f64) -> Option<usize> {
        if minor <= major.abs() {
            return None;
        }
        let len = self.place.length();
        let z = unit(axis);
        let x = ortho(z, x_axis);
        let y = cross(z, x);
        let c0 = add(c, mul(x, major));
        let t = (major.abs() / minor).acos();
        let a = self.axis2(c0, mul(y, -1.0), x);
        let circ = self.e(format!("CIRCLE('',#{a},{})", real(minor * len)));
        let arc = self.e(format!(
            "TRIMMED_CURVE('',#{circ},(PARAMETER_VALUE({})),(PARAMETER_VALUE({})),.T.,.PARAMETER.)",
            real(-t),
            real(t)
        ));
        let b = self.place.point(c);
        let b = self.cpt(b);
        let d = self.place.dir(z);
        let d = self.cdir(d);
        let ax = self.e(format!("AXIS1_PLACEMENT('',#{b},#{d})"));
        Some(self.e(format!("SURFACE_OF_REVOLUTION('',#{arc},#{ax})")))
    }

    fn nurbs_surface(&mut self, n: &NurbsSurface) -> Option<usize> {
        let dim = n.vertex_dimension as usize;
        let (nu, nv) = (n.u_control_vertex_count as usize, n.v_control_vertex_count as usize);
        if !(dim == 3 || dim == 4) || n.control_vertices.len() != nu * nv || nu == 0 || nv == 0 {
            return None;
        }
        let rational = n.rational && dim == 4;
        let mut rows = Vec::new();
        let mut wrows = Vec::new();
        for i in 0..nu {
            let mut row = Vec::new();
            let mut wrow = Vec::new();
            for j in 0..nv {
                let cv = &n.control_vertices[i * nv + j];
                let wt = if rational { cv[3] } else { 1.0 };
                let p = self.place.point([cv[0] / wt, cv[1] / wt, cv[2] / wt]);
                row.push(self.cpt(p));
                wrow.push(wt);
            }
            rows.push(refs(&row));
            wrows.push(reals(&wrow));
        }
        let grid = format!("({})", rows.join(","));
        let um = list(n.u_knot_multiplicities.iter());
        let vm = list(n.v_knot_multiplicities.iter());
        let uk = reals(&n.u_knots);
        let vk = reals(&n.v_knots);
        let (ud, vd) = (n.u_degree, n.v_degree);
        if rational {
            Some(self.e(format!(
                "(BOUNDED_SURFACE() B_SPLINE_SURFACE({ud},{vd},{grid},.UNSPECIFIED.,.F.,.F.,.F.) B_SPLINE_SURFACE_WITH_KNOTS({um},{vm},{uk},{vk},.UNSPECIFIED.) GEOMETRIC_REPRESENTATION_ITEM() RATIONAL_B_SPLINE_SURFACE(({})) REPRESENTATION_ITEM('') SURFACE())",
                wrows.join(",")
            )))
        } else {
            Some(self.e(format!(
                "B_SPLINE_SURFACE_WITH_KNOTS('',{ud},{vd},{grid},.UNSPECIFIED.,.F.,.F.,.F.,{um},{vm},{uk},{vk},.UNSPECIFIED.)"
            )))
        }
    }

    /// Points along a blend spine, in model space.
    fn spine_points(&self, id: u32, depth: usize) -> Option<Vec<V>> {
        if depth > 8 {
            return None;
        }
        let c = &self.m.curves[*self.curve_ix.get(&id)?];
        match &c.kind {
            CurveKind::Trimmed { basis_curve, .. } => self.spine_points(*basis_curve, depth + 1),
            CurveKind::Intersection { .. } => Some(self.intersection_points(id)),
            CurveKind::Nurbs(n) => {
                Some(nurbs_curve_points(n, (n.control_vertices.len() * 4).clamp(16, 400)))
            }
            CurveKind::Ellipse { center, normal, x_axis, major_radius, minor_radius } => {
                let x = ortho(v(*normal), v(*x_axis));
                let y = cross(unit(v(*normal)), x);
                Some(
                    (0..=64)
                        .map(|i| {
                            let a = std::f64::consts::TAU * i as f64 / 64.0;
                            add(
                                v(*center),
                                add(mul(x, major_radius * a.cos()), mul(y, minor_radius * a.sin())),
                            )
                        })
                        .collect(),
                )
            }
            CurveKind::SurfaceParametric { original_curve, surface, parameter_curve, .. } => {
                if let Some(o) = original_curve {
                    if let Some(p) = self.spine_points(*o, depth + 1) {
                        return Some(p);
                    }
                }
                self.sp_curve_points(*surface, *parameter_curve)
            }
            _ => None,
        }
    }

    /// Rolling-ball blend: the pipe of radius `r` around its spine.
    fn blend_surface(&mut self, spine: u32, r: f64) -> Option<usize> {
        let len = self.place.length();
        // Exact pipes: cylinder around a line, torus around a circle.
        let mut basis = spine;
        for _ in 0..8 {
            let c = &self.m.curves[*self.curve_ix.get(&basis)?];
            if let CurveKind::Trimmed { basis_curve, .. } = c.kind {
                basis = basis_curve;
            } else {
                break;
            }
        }
        let c = &self.m.curves[*self.curve_ix.get(&basis)?];
        match &c.kind {
            CurveKind::Line { point, direction } => {
                let d = v(*direction);
                let a = self.axis2(v(*point), d, any_perp(d));
                return Some(self.e(format!("CYLINDRICAL_SURFACE('',#{a},{})", real(r * len))));
            }
            CurveKind::Circle { center, normal, x_axis, radius } => {
                let a = self.axis2(v(*center), v(*normal), v(*x_axis));
                return Some(self.e(format!(
                    "TOROIDAL_SURFACE('',#{a},{},{})",
                    real(radius * len),
                    real(r * len)
                )));
            }
            _ => {}
        }
        let pts = self.spine_points(spine, 0)?;
        let pts: Vec<V> = pts.into_iter().map(|p| self.place.point(p)).collect();
        let pts = dedupe(&pts, 1e-6);
        if pts.len() < 2 {
            return None;
        }
        let rr = r * len;
        let closed = dist(pts[0], pts[pts.len() - 1]) < 1e-4;
        // Extend an open spine a little past its ends: blend faces can run
        // slightly beyond the stored chart.
        let mut sp = pts.clone();
        if !closed {
            let n = sp.len();
            let t0 = unit(sub(sp[1], sp[0]));
            let t1 = unit(sub(sp[n - 1], sp[n - 2]));
            let ext = rr.max(dist(sp[0], sp[n - 1]) * 0.02);
            sp.insert(0, sub(sp[0], mul(t0, ext)));
            let last = sp[sp.len() - 1];
            sp.push(add(last, mul(t1, ext)));
        }
        let (spine_poles, mults, knots) = cubic_through(&sp)?;
        // Frame at every spine pole: tangent from neighbouring poles,
        // rotation-minimising normal by double reflection.
        let np = spine_poles.len();
        let tangent = |i: usize| -> V {
            let a = spine_poles[i.saturating_sub(1)];
            let b = spine_poles[(i + 1).min(np - 1)];
            unit(sub(b, a))
        };
        let mut frames: Vec<(V, V, V)> = Vec::with_capacity(np);
        let t0 = tangent(0);
        let mut x = any_perp(t0);
        frames.push((t0, x, cross(t0, x)));
        for i in 1..np {
            let (ti, xi) = (frames[i - 1].0, frames[i - 1].1);
            let v1 = sub(spine_poles[i], spine_poles[i - 1]);
            let c1 = dot(v1, v1);
            let t1 = tangent(i);
            if c1 < 1e-20 {
                frames.push((t1, xi, cross(t1, xi)));
                continue;
            }
            let xl = sub(xi, mul(v1, 2.0 / c1 * dot(v1, xi)));
            let tl = sub(ti, mul(v1, 2.0 / c1 * dot(v1, ti)));
            let v2 = sub(t1, tl);
            let c2 = dot(v2, v2);
            x = if c2 < 1e-20 { xl } else { sub(xl, mul(v2, 2.0 / c2 * dot(v2, xl))) };
            x = ortho(t1, x);
            frames.push((t1, x, cross(t1, x)));
        }
        // Full circle as a rational quadratic with 9 poles (u), cubic along the spine (v).
        let h = std::f64::consts::FRAC_1_SQRT_2;
        let circle: [(f64, f64, f64); 9] = [
            (1.0, 0.0, 1.0),
            (1.0, 1.0, h),
            (0.0, 1.0, 1.0),
            (-1.0, 1.0, h),
            (-1.0, 0.0, 1.0),
            (-1.0, -1.0, h),
            (0.0, -1.0, 1.0),
            (1.0, -1.0, h),
            (1.0, 0.0, 1.0),
        ];
        let mut rows = Vec::new();
        let mut wrows = Vec::new();
        for (cx, cy, w) in circle {
            let mut row = Vec::new();
            let mut wrow = Vec::new();
            for (k, p) in spine_poles.iter().enumerate() {
                let (_, fx, fy) = frames[k];
                let q = add(*p, add(mul(fx, cx * rr), mul(fy, cy * rr)));
                row.push(self.cpt(q));
                wrow.push(w);
            }
            rows.push(refs(&row));
            wrows.push(reals(&wrow));
        }
        let grid = format!("({})", rows.join(","));
        Some(self.e(format!(
            "(BOUNDED_SURFACE() B_SPLINE_SURFACE(2,3,{grid},.UNSPECIFIED.,.T.,.F.,.F.) B_SPLINE_SURFACE_WITH_KNOTS((3,2,2,2,3),{},(0.,0.25,0.5,0.75,1.),{},.UNSPECIFIED.) GEOMETRIC_REPRESENTATION_ITEM() RATIONAL_B_SPLINE_SURFACE(({})) REPRESENTATION_ITEM('') SURFACE())",
            list(mults.iter()),
            reals(&knots),
            wrows.join(",")
        )))
    }


    /// Points along an edge (model space), used to find where a face lies.
    fn edge_points(&self, eid: u32) -> Vec<V> {
        let m = self.m;
        let Some(&ei) = self.edge_ix.get(&eid) else { return Vec::new() };
        let e = &m.edges[ei];
        let vpos = |vid: Option<u32>| -> Option<V> {
            let vx = &m.vertices[*self.vert_ix.get(&vid?)?];
            Some(v(m.points[*self.point_ix.get(&vx.point)?].position))
        };
        let (a, b) = (vpos(e.start_vertex), vpos(e.end_vertex));
        let mut out: Vec<V> = a.into_iter().chain(b).collect();
        let Some(cid) = self.edge_curve_id(ei) else { return out };
        let Some(&ci) = self.curve_ix.get(&cid) else { return out };
        let c = &m.curves[ci];
        let mut kind = &c.kind;
        let (mut pa, mut pb) = (a, b);
        if let CurveKind::Trimmed { basis_curve, start_point, end_point, .. } = kind {
            if let Some(&bi) = self.curve_ix.get(basis_curve) {
                kind = &m.curves[bi].kind;
                if pa.is_none() {
                    pa = Some(v(*start_point));
                    pb = Some(v(*end_point));
                    out.push(v(*start_point));
                    out.push(v(*end_point));
                }
            }
        }
        match kind {
            CurveKind::Circle { center, normal, x_axis, radius } => {
                let (c0, z) = (v(*center), unit(v(*normal)));
                let x = ortho(z, v(*x_axis));
                let y = cross(z, x);
                let ang = |p: V| -> f64 { let d = sub(p, c0); dot(d, y).atan2(dot(d, x)) };
                let (mut a0, mut a1) = match (pa, pb) {
                    (Some(p), Some(q)) if dist(p, q) > 1e-12 => (ang(p), ang(q)),
                    _ => (0.0, std::f64::consts::TAU),
                };
                if c.sense == Sense::Negative && pa.is_some() {
                    std::mem::swap(&mut a0, &mut a1);
                }
                while a1 <= a0 {
                    a1 += std::f64::consts::TAU;
                }
                let n = (((a1 - a0) / 0.1).ceil() as usize).clamp(2, 64);
                for k in 0..=n {
                    let t = a0 + (a1 - a0) * k as f64 / n as f64;
                    out.push(add(c0, add(mul(x, radius * t.cos()), mul(y, radius * t.sin()))));
                }
            }
            CurveKind::Line { .. } => {}
            _ => {
                if let Some(p) = self.spine_points(cid, 0) {
                    out.extend(p);
                }
            }
        }
        out
    }

    /// The surface of one face, with the seam of a periodic surface turned
    /// into the largest angular gap of the face, so that the face never
    /// straddles the seam (OCCT then trims it reliably).
    fn surface_with_seam(&mut self, sid: u32, face_id: u32) -> Option<usize> {
        let m = self.m;
        let s = &m.surfaces[*self.surf_ix.get(&sid)?];
        let (o, z, x0) = match &s.kind {
            SurfaceKind::Cylinder { point, axis, x_axis, .. }
            | SurfaceKind::Cone { point, axis, x_axis, .. } => (v(*point), v(*axis), v(*x_axis)),
            SurfaceKind::Sphere { center, axis, x_axis, .. }
            | SurfaceKind::Torus { center, axis, x_axis, .. } => (v(*center), v(*axis), v(*x_axis)),
            SurfaceKind::Spun { profile, base, axis, .. } => {
                let z = unit(v(*axis));
                let mut pts = self.spine_points(*profile, 0).unwrap_or_default();
                pts.extend(self.curve_start(*profile, 0));
                let r = pts.iter().map(|p| { let d = sub(*p, v(*base)); sub(d, mul(z, dot(d, z))) }).find(|d| len(*d) > 1e-9)?;
                (v(*base), z, r)
            }
            _ => return None,
        };
        let z = unit(z);
        let x0 = ortho(z, x0);
        let y0 = cross(z, x0);
        let fi = *self.face_ix.get(&face_id)?;
        let angle_of = |p: V| -> Option<f64> {
            let d = sub(p, o);
            let (px, py) = (dot(d, x0), dot(d, y0));
            (px.hypot(py) > 1e-9).then(|| py.atan2(px))
        };
        // Largest empty angular gap of a set of angles: (gap, start angle).
        let gap = |mut a: Vec<f64>| -> Option<(f64, f64)> {
            if a.len() < 2 {
                return None;
            }
            a.sort_by(f64::total_cmp);
            let tau = std::f64::consts::TAU;
            let (mut best, mut at) = (a[0] + tau - a[a.len() - 1], a[a.len() - 1]);
            for w in a.windows(2) {
                if w[1] - w[0] > best {
                    best = w[1] - w[0];
                    at = w[0];
                }
            }
            Some((best, at))
        };
        // Per loop: does it go all the way round the axis?
        let mut wrapping = false;
        let mut partial: Vec<f64> = Vec::new();
        let mut all: Vec<f64> = Vec::new();
        for l in &m.faces[fi].loops {
            let Some(&li) = self.loop_ix.get(l) else { continue };
            let mut a: Vec<f64> = Vec::new();
            for h in &m.loops[li].half_edges {
                if let Some(e) = self.fin_ix.get(h).and_then(|i| m.half_edges[*i].edge) {
                    a.extend(self.edge_points(e).into_iter().filter_map(angle_of));
                }
            }
            all.extend(&a);
            match gap(a.clone()) {
                Some((g, _)) if g < 0.4 => wrapping = true,
                Some(_) => partial.extend(a),
                None => {}
            }
        }
        let (best, at) = if wrapping {
            // A band round the axis: keep the seam clear of the holes in it.
            if partial.is_empty() {
                // Rings only: put the seam through the start of a rebuilt
                // ring curve, so neither of its halves crosses the seam.
                let mut start = None;
                for l in &m.faces[fi].loops {
                    let Some(&li) = self.loop_ix.get(l) else { continue };
                    for h in &m.loops[li].half_edges {
                        let Some(eid) = self.fin_ix.get(h).and_then(|i| m.half_edges[*i].edge) else { continue };
                        let Some(&ei) = self.edge_ix.get(&eid) else { continue };
                        if m.edges[ei].start_vertex.is_some() {
                            continue;
                        }
                        let Some(cid) = self.edge_curve_id(ei) else { continue };
                        let approx = self.curve_ix.get(&cid).is_some_and(|i| {
                            matches!(m.curves[*i].kind, CurveKind::Intersection { .. } | CurveKind::SurfaceParametric { .. } | CurveKind::Nurbs(_))
                        });
                        if approx && start.is_none() {
                            start = self.curve_start(cid, 0).and_then(angle_of);
                        }
                    }
                }
                let a = start?;
                (0.0, a)
            } else {
                gap(partial)?
            }
        } else {
            let g = gap(all)?;
            if g.0 < 0.4 {
                return None;
            }
            g
        };
        let theta = at + best / 2.0;
        let x = add(mul(x0, theta.cos()), mul(y0, theta.sin()));
        self.seam_hint = Some((o, z, x));
        let len = self.place.length();
        match &s.kind {
            SurfaceKind::Cylinder { radius, .. } => {
                let a = self.axis2(o, z, x);
                Some(self.e(format!("CYLINDRICAL_SURFACE('',#{a},{})", real(radius * len))))
            }
            SurfaceKind::Sphere { radius, .. } => {
                let a = self.axis2(o, z, x);
                Some(self.e(format!("SPHERICAL_SURFACE('',#{a},{})", real(radius * len))))
            }
            SurfaceKind::Torus { major_radius, minor_radius, .. } => {
                if *major_radius <= 0.0 {
                    return None;
                }
                let a = self.axis2(o, z, x);
                Some(self.e(format!(
                    "TOROIDAL_SURFACE('',#{a},{},{})",
                    real(major_radius * len),
                    real(minor_radius * len)
                )))
            }
            SurfaceKind::Cone { radius, sin_half_angle, cos_half_angle, .. } => {
                let mut ang = sin_half_angle.atan2(*cos_half_angle);
                let mut ax = z;
                if ang < 0.0 {
                    ang = -ang;
                    ax = mul(ax, -1.0);
                }
                if ang > std::f64::consts::FRAC_PI_2 {
                    ang = std::f64::consts::PI - ang;
                    ax = mul(ax, -1.0);
                }
                let a = self.axis2(o, ax, x);
                Some(self.e(format!(
                    "CONICAL_SURFACE('',#{a},{},{})",
                    real(radius.abs() * len),
                    real(ang)
                )))
            }
            SurfaceKind::Spun { profile, .. } => {
                // Revolve a copy of the profile turned by theta about the axis.
                let (c, s_) = (theta.cos(), theta.sin());
                let k = z;
                let mut r = [[0.0; 3]; 3];
                for (i, row) in r.iter_mut().enumerate() {
                    for (j, val) in row.iter_mut().enumerate() {
                        let kk = k[i] * k[j] * (1.0 - c);
                        let id = if i == j { c } else { 0.0 };
                        let cr = match (i, j) {
                            (0, 1) => -k[2], (0, 2) => k[1], (1, 0) => k[2],
                            (1, 2) => -k[0], (2, 0) => -k[1], (2, 1) => k[0],
                            _ => 0.0,
                        } * s_;
                        *val = id + kk + cr;
                    }
                }
                let rot = Place { r, t: [0.0; 3], s: 1.0 };
                let t = sub(o, rot.rot(o));
                let rot = Place { t, ..rot };
                let saved_place = self.place;
                let saved_cache = std::mem::take(&mut self.c_curve);
                self.place = saved_place.then(&rot);
                let curve = self.curve(*profile);
                self.place = saved_place;
                self.c_curve = saved_cache;
                let curve = curve?;
                let b = self.place.point(o);
                let b = self.cpt(b);
                let d = self.place.dir(mul(z, -1.0));
                let d = self.cdir(d);
                let ax = self.e(format!("AXIS1_PLACEMENT('',#{b},#{d})"));
                Some(self.e(format!("SURFACE_OF_REVOLUTION('',#{curve},#{ax})")))
            }
            _ => None,
        }
    }

    // ----- topology
    fn vertex(&mut self, id: u32) -> Option<usize> {
        if let Some(x) = self.c_vert.get(&id) {
            return Some(*x);
        }
        let m = self.m;
        let vx = &m.vertices[*self.vert_ix.get(&id)?];
        let p = &m.points[*self.point_ix.get(&vx.point)?];
        let pp = self.place.point(v(p.position));
        let c = self.cpt(pp);
        let r = self.e(format!("VERTEX_POINT('',#{c})"));
        self.c_vert.insert(id, r);
        Some(r)
    }

    fn edge_curve_id(&self, edge_ix: usize) -> Option<u32> {
        let m = self.m;
        let e = &m.edges[edge_ix];
        if let Some(c) = e.curve {
            return Some(c);
        }
        e.half_edges
            .iter()
            .filter_map(|f| self.fin_ix.get(f).map(|i| &m.half_edges[*i]))
            .find_map(|f| f.curve)
    }

    fn edge(&mut self, id: u32) -> Option<usize> {
        if let Some(x) = self.c_edge.get(&id) {
            return *x;
        }
        let r = self.edge_uncached(id);
        self.c_edge.insert(id, r);
        r
    }

    fn vertex_pos(&self, vid: u32) -> Option<V> {
        let m = self.m;
        let vx = &m.vertices[*self.vert_ix.get(&vid)?];
        Some(v(m.points[*self.point_ix.get(&vx.point)?].position))
    }

    /// For a curve that is not closed, whether point `a` comes before `b`
    /// along its natural direction. `None` for closed/periodic curves.
    fn precedes(&self, cid: u32, a: V, b: V) -> Option<bool> {
        let c = &self.m.curves[*self.curve_ix.get(&cid)?];
        let nearest = |pts: &[V], p: V| -> usize {
            let mut best = (f64::MAX, 0);
            for (i, q) in pts.iter().enumerate() {
                let d = dist(*q, p);
                if d < best.0 {
                    best = (d, i);
                }
            }
            best.1
        };
        match &c.kind {
            CurveKind::Line { direction, .. } => Some(dot(sub(b, a), v(*direction)) >= 0.0),
            CurveKind::Intersection { .. } | CurveKind::SurfaceParametric { .. } => {
                let pts = self.spine_points(cid, 0)?;
                if pts.len() < 2 || dist(pts[0], pts[pts.len() - 1]) < 1e-7 {
                    return None;
                }
                let (ia, ib) = (nearest(&pts, a), nearest(&pts, b));
                if ia != ib {
                    return Some(ia < ib);
                }
                let next = pts[(ia + 1).min(pts.len() - 1)];
                let prev = pts[ia.saturating_sub(1)];
                Some(dot(sub(b, a), sub(next, prev)) >= 0.0)
            }
            CurveKind::Nurbs(n) if !n.periodic && !n.closed => {
                let pts = nurbs_curve_points(n, 128);
                if pts.len() < 2 || dist(pts[0], pts[pts.len() - 1]) < 1e-7 {
                    return None;
                }
                let (ia, ib) = (nearest(&pts, a), nearest(&pts, b));
                if ia != ib {
                    return Some(ia < ib);
                }
                let next = pts[(ia + 1).min(pts.len() - 1)];
                let prev = pts[ia.saturating_sub(1)];
                Some(dot(sub(b, a), sub(next, prev)) >= 0.0)
            }
            _ => None,
        }
    }

    fn edge_uncached(&mut self, id: u32) -> Option<usize> {
        let m = self.m;
        let ei = *self.edge_ix.get(&id)?;
        let e = &m.edges[ei];
        // The curve: the edge's own, else the first FIN's (tolerant edges).
        let fin0 = e
            .half_edges
            .iter()
            .filter_map(|f| self.fin_ix.get(f).map(|i| &m.half_edges[*i]))
            .find(|f| !f.dummy);
        let (cid, from_fin) = match e.curve {
            Some(c) => (Some(c), false),
            None => (fin0.and_then(|f| f.curve), true),
        };
        let curve = cid.and_then(|c| self.curve(c));
        let cgeo = cid.and_then(|c| self.curve_ix.get(&c)).map(|i| &m.curves[*i]);
        // Trim details and the basis the STEP curve is built on.
        let mut basis = cid;
        let mut trim: Option<(V, f64, f64)> = None; // start point, start param, end param
        let mut basis_sense = Sense::Positive;
        if let Some(c) = cgeo {
            if let CurveKind::Trimmed { basis_curve, start_point, start_parameter, end_parameter, .. } = &c.kind {
                basis = Some(*basis_curve);
                trim = Some((v(*start_point), *start_parameter, *end_parameter));
                basis_sense = self.curve_ix.get(basis_curve).map_or(Sense::Positive, |i| m.curves[*i].sense);
            }
        }
        let descending = trim.is_some_and(|(_, a, b)| a > b || (a == b && basis_sense == Sense::Negative));
        let ring = match (e.start_vertex, e.end_vertex) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        };
        let (vs, ve) = match (e.start_vertex, e.end_vertex) {
            (Some(a), Some(b)) => (self.vertex(a)?, self.vertex(b)?),
            (Some(a), None) | (None, Some(a)) => {
                let x = self.vertex(a)?;
                (x, x)
            }
            (None, None) => {
                let mut start = cid.and_then(|c| self.curve_start(c, 0))?;
                if let (Some((o, z, x)), Some(CurveKind::Circle { center, normal, radius, .. })) =
                    (self.seam_hint, cgeo.map(|c| &c.kind))
                {
                    let d = sub(v(*center), o);
                    let off_axis = len(sub(d, mul(z, dot(d, z))));
                    if off_axis < 1e-7 && len(cross(unit(v(*normal)), z)) < 1e-7 {
                        start = add(v(*center), mul(x, *radius));
                    }
                }
                let vx = if let Some(x) = self.ring_vert.get(&id) {
                    *x
                } else {
                    let pp = self.place.point(start);
                    let c = self.cpt(pp);
                    let x = self.e(format!("VERTEX_POINT('',#{c})"));
                    self.ring_vert.insert(id, x);
                    x
                };
                (vx, vx)
            }
        };
        let Some(curve) = curve else {
            // No usable curve: a straight edge between its vertices.
            let (a, b) = (e.start_vertex?, e.end_vertex?);
            let (pa, pb) = (self.vertex_pos(a)?, self.vertex_pos(b)?);
            if dist(pa, pb) < 1e-12 {
                return None;
            }
            let p = self.place.point(pa);
            let p = self.cpt(p);
            let d = self.place.dir(sub(pb, pa));
            let d = self.cdir(d);
            let vec = self.e(format!("VECTOR('',#{d},1.)"));
            let l = self.e(format!("LINE('',#{p},#{vec})"));
            return Some(self.e(format!("EDGE_CURVE('',#{vs},#{ve},#{l},.T.)")));
        };
        let csense = cgeo.map_or(Sense::Positive, |c| c.sense);
        let same_sense = if ring {
            // Built along the curve; the FINs are oriented from their senses.
            let reference = if from_fin { fin0.map_or(Sense::Positive, |f| f.sense) } else { csense };
            self.ring_dirs.insert(id, (reference, descending));
            // A closed edge on a rebuilt (non-periodic) curve: OCCT trims such
            // edges unreliably, so it is split in two at a middle point.
            let approx = basis
                .and_then(|b| self.curve_ix.get(&b))
                .is_some_and(|i| matches!(m.curves[*i].kind, CurveKind::Intersection { .. } | CurveKind::SurfaceParametric { .. } | CurveKind::Nurbs(_)));
            if approx {
                let pts = basis.and_then(|b| self.spine_points(b, 0)).unwrap_or_default();
                if pts.len() >= 3 {
                    let mid = self.place.point(pts[pts.len() / 2]);
                    let c = self.cpt(mid);
                    let vb = self.e(format!("VERTEX_POINT('',#{c})"));
                    let e1 = self.e(format!("EDGE_CURVE('',#{vs},#{vb},#{curve},.T.)"));
                    let e2 = self.e(format!("EDGE_CURVE('',#{vb},#{ve},#{curve},.T.)"));
                    self.split_ring.insert(id, e2);
                    return Some(e1);
                }
            }
            true
        } else {
            let (a, b) = (e.start_vertex?, e.end_vertex?);
            let (pa, pb) = (self.vertex_pos(a)?, self.vertex_pos(b)?);
            if let Some(order) = basis.and_then(|bc| self.precedes(bc, pa, pb)) {
                order
            } else if let Some((sp, _, _)) = trim {
                (dist(pa, sp) <= dist(pb, sp)) == !descending
            } else if from_fin {
                fin0.is_some_and(|f| f.vertex == Some(b))
            } else {
                csense != Sense::Negative
            }
        };
        Some(self.e(format!("EDGE_CURVE('',#{vs},#{ve},#{curve},{})", bool_(same_sense))))
    }

    fn face_loop(&mut self, loop_id: u32) -> Option<usize> {
        let m = self.m;
        let l = &m.loops[*self.loop_ix.get(&loop_id)?];
        // Walk the fins in order along their forward links.
        let mut order: Vec<u32> = Vec::new();
        if let Some(&first) = l.half_edges.first() {
            let mut cur = first;
            for _ in 0..=l.half_edges.len() {
                order.push(cur);
                let next = self.fin_ix.get(&cur).and_then(|i| m.half_edges[*i].forward);
                match next {
                    Some(n) if n != first => cur = n,
                    _ => break,
                }
            }
            if order.len() != l.half_edges.len() {
                order = l.half_edges.clone();
            }
        }
        let mut oes = Vec::new();
        for fid in order {
            let Some(&fi) = self.fin_ix.get(&fid) else { continue };
            let f = &m.half_edges[fi];
            if f.dummy {
                continue;
            }
            let Some(eid) = f.edge else { continue };
            let Some(ec) = self.edge(eid) else { return None };
            let e = &m.edges[*self.edge_ix.get(&eid)?];
            let forward = match (f.vertex, e.start_vertex, e.end_vertex) {
                (Some(fv), Some(s), Some(en)) if s != en => fv == en,
                _ => match self.ring_dirs.get(&eid) {
                    Some((reference, flip)) => (f.sense == *reference) != *flip,
                    None => f.sense != Sense::Negative,
                },
            };
            if let Some(&e2) = self.split_ring.get(&eid) {
                let (a, b) = if forward { (ec, e2) } else { (e2, ec) };
                oes.push(self.e(format!("ORIENTED_EDGE('',*,*,#{a},{})", bool_(forward))));
                oes.push(self.e(format!("ORIENTED_EDGE('',*,*,#{b},{})", bool_(forward))));
                continue;
            }
            oes.push(self.e(format!("ORIENTED_EDGE('',*,*,#{ec},{})", bool_(forward))));
        }
        if oes.is_empty() {
            return None;
        }
        let el = self.e(format!("EDGE_LOOP('',{})", refs(&oes)));
        Some(self.e(format!("FACE_BOUND('',#{el},.T.)")))
    }

    fn face(&mut self, face_id: u32) -> Option<usize> {
        let m = self.m;
        let f = &m.faces[*self.face_ix.get(&face_id)?];
        let sid = f.surface?;
        let s_sense = m.surfaces.get(*self.surf_ix.get(&sid)?)?.sense;
        self.seam_hint = None;
        let seam = if cfg!(not(target_arch = "wasm32")) && std::env::var("NOSEAM").is_ok() { None } else { self.surface_with_seam(sid, face_id) };
        let surf = match seam {
            Some(x) => x,
            None => self.surface(sid)?,
        };
        let mut bounds = Vec::new();
        for l in &f.loops {
            match self.face_loop(*l) {
                Some(b) => bounds.push(b),
                None => {
                    // A loop made of an isolated vertex (cone apex) has no edges; skip it.
                    let li = self.loop_ix.get(l)?;
                    let has_edges = m.loops[*li].half_edges.iter().any(|h| {
                        self.fin_ix.get(h).is_some_and(|i| m.half_edges[*i].edge.is_some())
                    });
                    if has_edges {
                        return None;
                    }
                }
            }
        }
        let same = (f.sense == Sense::Negative) == (s_sense == Sense::Negative);
        Some(self.e(format!("ADVANCED_FACE('',{},#{surf},{})", refs(&bounds), bool_(same))))
    }

    fn body_faces(&self, body_ix: usize) -> Vec<u32> {
        let m = self.m;
        let b = &m.bodies[body_ix];
        let shell_ix: HashMap<u32, usize> = m.shells.iter().enumerate().map(|(i, s)| (s.id, i)).collect();
        let region_ix: HashMap<u32, usize> = m.regions.iter().enumerate().map(|(i, s)| (s.id, i)).collect();
        let mut faces = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for r in &b.regions {
            let Some(ri) = region_ix.get(r) else { continue };
            for s in &m.regions[*ri].shells {
                let Some(si) = shell_ix.get(s) else { continue };
                let sh = &m.shells[*si];
                for f in sh.back_faces.iter().chain(sh.front_faces.iter()) {
                    if seen.insert(*f) {
                        faces.push(*f);
                    }
                }
            }
        }
        faces
    }

    fn reset_occurrence(&mut self, place: Place) {
        self.place = place;
        self.c_curve.clear();
        self.c_surf.clear();
        self.c_vert.clear();
        self.c_edge.clear();
        self.ring_vert.clear();
        self.split_ring.clear();
    }

    /// Writes one body occurrence; returns the representation item id.
    fn body_item(&mut self, body_ix: usize) -> Option<usize> {
        let faces = self.body_faces(body_ix);
        let mut ids = Vec::new();
        for f in faces {
            match self.face(f) {
                Some(x) => {
                    #[cfg(not(target_arch = "wasm32"))]
                    if std::env::var("XTDEBUG").is_ok() {
                        let fi = self.face_ix[&f];
                        let sk = self.m.faces[fi].surface.and_then(|s| self.surf_ix.get(&s)).map(|i| self.m.surfaces[*i].kind.as_str());
                        eprintln!("face #{} = xt face {f} surface {sk:?} loops {}", ids.len(), self.m.faces[fi].loops.len());
                    }
                    ids.push(x);
                    self.written_faces += 1;
                }
                None => {
                    self.skipped_faces += 1;
                    #[cfg(not(target_arch = "wasm32"))]
                    if std::env::var("XTDEBUG").is_ok() {
                        let fi = self.face_ix[&f];
                        let sk = self.m.faces[fi].surface.and_then(|s| self.surf_ix.get(&s)).map(|i| self.m.surfaces[*i].kind.as_str());
                        eprintln!("skipped face {f} surface {sk:?}");
                    }
                }
            }
        }
        if ids.is_empty() {
            return None;
        }
        let kind = self.m.bodies[body_ix].kind;
        if kind == BodyKind::Solid {
            let sh = self.e(format!("CLOSED_SHELL('',{})", refs(&ids)));
            Some(self.e(format!("MANIFOLD_SOLID_BREP('',#{sh})")))
        } else {
            let sh = self.e(format!("OPEN_SHELL('',{})", refs(&ids)));
            Some(self.e(format!("SHELL_BASED_SURFACE_MODEL('',(#{sh}))")))
        }
    }
}

/// Removes consecutive points closer than `tol`.
fn dedupe(pts: &[V], tol: f64) -> Vec<V> {
    let mut out: Vec<V> = Vec::with_capacity(pts.len());
    for p in pts {
        if out.last().is_none_or(|q| dist(*q, *p) > tol) {
            out.push(*p);
        }
    }
    out
}

/// Cubic B-spline (C1, Catmull-Rom tangents, chord-length parameters) through points.
/// Returns poles, knot multiplicities and distinct knots.
fn cubic_through(pts: &[V]) -> Option<(Vec<V>, Vec<u16>, Vec<f64>)> {
    let p = dedupe(pts, 1e-7);
    let n = p.len();
    if n < 2 {
        return None;
    }
    let closed = n > 3 && dist(p[0], p[n - 1]) < 1e-5;
    let mut t = vec![0.0; n];
    for i in 1..n {
        t[i] = t[i - 1] + dist(p[i], p[i - 1]);
    }
    let total = t[n - 1];
    if total <= 0.0 {
        return None;
    }
    for x in &mut t {
        *x /= total;
    }
    let tan = |i: usize| -> V {
        if n == 2 {
            return mul(sub(p[1], p[0]), 1.0 / (t[1] - t[0]));
        }
        if i == 0 || i == n - 1 {
            if closed {
                // wrap: neighbours across the closing point
                let a = p[n - 2];
                let b = p[1];
                let dt = (t[n - 1] - t[n - 2]) + (t[1] - t[0]);
                return mul(sub(b, a), 1.0 / dt);
            }
            let (a, b, dt) = if i == 0 { (p[0], p[1], t[1] - t[0]) } else { (p[n - 2], p[n - 1], t[n - 1] - t[n - 2]) };
            return mul(sub(b, a), 1.0 / dt);
        }
        mul(sub(p[i + 1], p[i - 1]), 1.0 / (t[i + 1] - t[i - 1]))
    };
    let mut poles = vec![p[0]];
    for i in 0..n - 1 {
        let h = t[i + 1] - t[i];
        poles.push(add(p[i], mul(tan(i), h / 3.0)));
        poles.push(sub(p[i + 1], mul(tan(i + 1), h / 3.0)));
        poles.push(p[i + 1]);
    }
    let mut mults = vec![4u16];
    mults.extend(std::iter::repeat_n(3u16, n - 2));
    mults.push(4);
    Some((poles, mults, t))
}


/// Closest point on an analytic surface and the natural normal there.
fn closest_on(kind: &SurfaceKind, p: V) -> Option<(V, V)> {
    match kind {
        SurfaceKind::Plane { point, normal, .. } => {
            let n = unit(v(*normal));
            Some((sub(p, mul(n, dot(sub(p, v(*point)), n))), n))
        }
        SurfaceKind::Cylinder { point, axis, radius, .. } => {
            let z = unit(v(*axis));
            let d = sub(p, v(*point));
            let h = dot(d, z);
            let q = sub(d, mul(z, h));
            if len(q) < 1e-12 {
                return None;
            }
            let n = unit(q);
            Some((add(v(*point), add(mul(z, h), mul(n, *radius))), n))
        }
        SurfaceKind::Sphere { center, radius, .. } => {
            let d = sub(p, v(*center));
            if len(d) < 1e-12 {
                return None;
            }
            let n = unit(d);
            Some((add(v(*center), mul(n, *radius)), n))
        }
        SurfaceKind::Cone { point, axis, radius, sin_half_angle, cos_half_angle, .. } => {
            let z = unit(v(*axis));
            let d = sub(p, v(*point));
            let h = dot(d, z);
            let q = sub(d, mul(z, h));
            if len(q) < 1e-12 {
                return None;
            }
            let e = unit(q);
            let rho = len(q);
            let (sa, ca) = (*sin_half_angle, *cos_half_angle);
            // generator through (h=0, rho=r) with direction (cos a, sin a)
            let t = h * ca + (rho - radius) * sa;
            let (fh, fr) = (t * ca, radius + t * sa);
            let foot = add(v(*point), add(mul(z, fh), mul(e, fr)));
            let n = unit(add(mul(e, ca), mul(z, -sa)));
            Some((foot, n))
        }
        SurfaceKind::Torus { center, axis, major_radius, minor_radius, .. } => {
            let z = unit(v(*axis));
            let d = sub(p, v(*center));
            let h = dot(d, z);
            let q = sub(d, mul(z, h));
            if len(q) < 1e-12 {
                return None;
            }
            let e = unit(q);
            let rho = len(q);
            let (dr, dh) = (rho - major_radius, h);
            let l = dr.hypot(dh);
            if l < 1e-12 {
                return None;
            }
            let (ur, uh) = (dr / l, dh / l);
            let foot = add(v(*center), add(mul(e, major_radius + minor_radius * ur), mul(z, minor_radius * uh)));
            Some((foot, unit(add(mul(e, ur), mul(z, uh)))))
        }
        _ => None,
    }
}

/// Point on a surface at XT parameters (u, v), for the surface types whose
/// parameterisation the XT reference documents simply.
fn eval_surface(kind: &SurfaceKind, u: f64, w: f64) -> Option<V> {
    match kind {
        SurfaceKind::Plane { point, normal, x_axis } => {
            let x = ortho(v(*normal), v(*x_axis));
            let y = cross(unit(v(*normal)), x);
            Some(add(v(*point), add(mul(x, u), mul(y, w))))
        }
        SurfaceKind::Cylinder { point, axis, radius, x_axis } => {
            let z = unit(v(*axis));
            let x = ortho(z, v(*x_axis));
            let y = cross(z, x);
            Some(add(v(*point), add(mul(z, w), mul(add(mul(x, u.cos()), mul(y, u.sin())), *radius))))
        }
        SurfaceKind::Sphere { center, radius, axis, x_axis } => {
            let z = unit(v(*axis));
            let x = ortho(z, v(*x_axis));
            let y = cross(z, x);
            let ring = add(mul(x, u.cos()), mul(y, u.sin()));
            Some(add(v(*center), mul(add(mul(ring, w.cos()), mul(z, w.sin())), *radius)))
        }
        SurfaceKind::Torus { center, axis, major_radius, minor_radius, x_axis } => {
            let z = unit(v(*axis));
            let x = ortho(z, v(*x_axis));
            let y = cross(z, x);
            let ring = add(mul(x, u.cos()), mul(y, u.sin()));
            Some(add(
                v(*center),
                add(mul(ring, major_radius + minor_radius * w.cos()), mul(z, minor_radius * w.sin())),
            ))
        }
        SurfaceKind::Nurbs(n) => {
            let (nu, nv) = (n.u_control_vertex_count as usize, n.v_control_vertex_count as usize);
            let uk = expand_knots(&n.u_knots, &n.u_knot_multiplicities);
            let vk = expand_knots(&n.v_knots, &n.v_knot_multiplicities);
            let cols: Vec<Vec<f64>> = (0..nu)
                .map(|i| {
                    let row: Vec<Vec<f64>> = (0..nv)
                        .map(|j| {
                            let cv = &n.control_vertices[i * nv + j];
                            if n.rational { cv.clone() } else { vec![cv[0], cv[1], cv[2], 1.0] }
                        })
                        .collect();
                    eval_nurbs(n.v_degree as usize, &vk, &row, w)
                })
                .collect();
            let p = eval_nurbs(n.u_degree as usize, &uk, &cols, u);
            if p.len() < 4 || p[3].abs() < 1e-300 {
                return None;
            }
            Some([p[0] / p[3], p[1] / p[3], p[2] / p[3]])
        }
        _ => None,
    }
}

// ---------------------------------------------------------------- model reading

/// Parses X_T text or X_B binary bytes into the B-Rep model.
pub fn read_model(bytes: &[u8]) -> Result<BrepModel, String> {
    let limits = DocumentLimits::default();
    let inspect = InspectionLimits { max_file_size: limits.max_file_size, max_string_bytes: limits.max_string_bytes };
    let registry = BuiltinProfileRegistry::compiled().map_err(|e| e.to_string())?;
    let is_text = bytes.starts_with(b"**") || bytes.iter().take(64).all(|b| b.is_ascii());
    if is_text {
        let header = inspect_xt(bytes, inspect).map_err(|e| e.to_string())?;
        let key = SchemaKey::parse(&header.schema_key).map_err(|e| e.to_string())?;
        let provider = registry
            .provider_for_key(&key)
            .ok_or_else(|| format!("unsupported Parasolid schema {}", header.schema_key))?;
        let doc = parse_xt(bytes, &provider, limits).map_err(|e| e.to_string())?;
        map_xt_brep(&doc).map_err(|e| e.to_string())
    } else {
        let header = inspect_xb(bytes, inspect).map_err(|e| e.to_string())?;
        let key = SchemaKey::parse(&header.schema_key).map_err(|e| e.to_string())?;
        let provider = registry
            .provider_for_key(&key)
            .ok_or_else(|| format!("unsupported Parasolid schema {}", header.schema_key))?;
        let doc = parse_xb(bytes, &provider, limits).map_err(|e| e.to_string())?;
        map_xb_brep(&doc).map_err(|e| e.to_string())
    }
}

fn body_name(m: &BrepModel, body_id: u32) -> Option<String> {
    const KEYS: [&str; 4] = ["ATTRIB_XPARASOLID_NAME", "SDL/TYSA_NAME", "SWIMPLICITBODYNAME_ID", "SDL/TYSA_DESCRIPTION"];
    for key in KEYS {
        for a in &m.attributes {
            if a.identifier != key || a.owner != AttributeOwner::Body(body_id) {
                continue;
            }
            for f in &a.fields {
                let s = match f {
                    AttributeField::Text(s) | AttributeField::Unicode(s) => s.trim(),
                    _ => continue,
                };
                if s.is_empty() || s.eq_ignore_ascii_case("none") {
                    continue;
                }
                let s = if key == "SWIMPLICITBODYNAME_ID" {
                    // "base-1-solid1" -> "base-1"
                    s.rsplit_once("-solid").map_or(s, |(a, _)| a)
                } else {
                    s
                };
                return Some(s.to_string());
            }
        }
    }
    None
}

fn place_of(t: &parasolid_core::brep::Transform) -> Place {
    Place { r: t.rotation, t: v(t.translation), s: if t.scale == 0.0 { 1.0 } else { t.scale } }
}

/// Every placed occurrence of every body: (body index, placement).
fn occurrences(m: &BrepModel) -> Vec<(usize, Place)> {
    let body_ix: HashMap<u32, usize> = m.bodies.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
    let asm_ix: HashMap<u32, usize> = m.assemblies.iter().enumerate().map(|(i, a)| (a.id, i)).collect();
    let inst_ix: HashMap<u32, usize> = m.instances.iter().enumerate().map(|(i, a)| (a.id, i)).collect();
    let mut out = Vec::new();
    let mut placed = vec![false; m.bodies.len()];
    // Roots: assemblies that no instance refers to.
    let roots: Vec<usize> = m
        .assemblies
        .iter()
        .enumerate()
        .filter(|(_, a)| a.referencing_instances.is_empty())
        .map(|(i, _)| i)
        .collect();
    fn walk(
        m: &BrepModel,
        a: usize,
        place: Place,
        depth: usize,
        asm_ix: &HashMap<u32, usize>,
        inst_ix: &HashMap<u32, usize>,
        body_ix: &HashMap<u32, usize>,
        out: &mut Vec<(usize, Place)>,
        placed: &mut [bool],
    ) {
        if depth > 32 || out.len() > 20000 {
            return;
        }
        for iid in &m.assemblies[a].instances {
            let Some(&ii) = inst_ix.get(iid) else { continue };
            let inst = &m.instances[ii];
            if inst.negative {
                continue;
            }
            let p = inst.transform.as_ref().map_or(place, |t| place.then(&place_of(t)));
            match inst.part {
                InstancePart::Body(b) => {
                    if let Some(&bi) = body_ix.get(&b) {
                        out.push((bi, p));
                        placed[bi] = true;
                    }
                }
                InstancePart::Assembly(s) => {
                    if let Some(&si) = asm_ix.get(&s) {
                        walk(m, si, p, depth + 1, asm_ix, inst_ix, body_ix, out, placed);
                    }
                }
            }
        }
    }
    for r in roots {
        walk(m, r, Place::identity(), 0, &asm_ix, &inst_ix, &body_ix, &mut out, &mut placed);
    }
    for (i, p) in placed.iter().enumerate() {
        if !*p {
            out.push((i, Place::identity()));
        }
    }
    out
}

/// Result of a conversion.
pub struct Converted {
    pub step: String,
    pub bodies: usize,
    pub faces_written: usize,
    pub faces_skipped: usize,
}

/// Converts Parasolid X_T / X_B bytes into STEP text.
pub fn convert(bytes: &[u8], file_name: &str) -> Result<Converted, String> {
    let m = read_model(bytes)?;
    if m.bodies.is_empty() {
        return Err("no bodies found in this Parasolid file".into());
    }
    let mut w = Writer::new(&m);
    // Shared contexts and units.
    let app = w.e("APPLICATION_CONTEXT('core data for automotive mechanical design processes')");
    w.e(format!("APPLICATION_PROTOCOL_DEFINITION('international standard','automotive_design',2000,#{app})"));
    let pc = w.e(format!("PRODUCT_CONTEXT('',#{app},'mechanical')"));
    let pdc = w.e(format!("PRODUCT_DEFINITION_CONTEXT('part definition',#{app},'design')"));
    let mm = w.e("( LENGTH_UNIT() NAMED_UNIT(*) SI_UNIT(.MILLI.,.METRE.) )");
    let rad = w.e("( NAMED_UNIT(*) PLANE_ANGLE_UNIT() SI_UNIT($,.RADIAN.) )");
    let sr = w.e("( NAMED_UNIT(*) SI_UNIT($,.STERADIAN.) SOLID_ANGLE_UNIT() )");
    let unc = w.e(format!("UNCERTAINTY_MEASURE_WITH_UNIT(LENGTH_MEASURE(1.E-03),#{mm},'distance_accuracy_value','confusion accuracy')"));
    let ctx = w.e(format!("( GEOMETRIC_REPRESENTATION_CONTEXT(3) GLOBAL_UNCERTAINTY_ASSIGNED_CONTEXT((#{unc})) GLOBAL_UNIT_ASSIGNED_CONTEXT((#{mm},#{rad},#{sr})) REPRESENTATION_CONTEXT('Context #1','3D Context with UNIT and UNCERTAINTY') )"));

    let occ = occurrences(&m);
    let mut counts: HashMap<usize, usize> = HashMap::new();
    for (bi, _) in &occ {
        *counts.entry(*bi).or_default() += 1;
    }
    let mut seen: HashMap<usize, usize> = HashMap::new();
    let mut written = 0;
    for (n, (bi, place)) in occ.iter().enumerate() {
        let b = &m.bodies[*bi];
        if b.kind == BodyKind::Wire {
            continue;
        }
        w.reset_occurrence(*place);
        let Some(item) = w.body_item(*bi) else { continue };
        written += 1;
        let base = body_name(&m, b.id).unwrap_or_else(|| {
            if occ.len() == 1 && !file_name.is_empty() {
                file_name.to_string()
            } else {
                format!("Body {}", n + 1)
            }
        });
        let k = seen.entry(*bi).or_default();
        *k += 1;
        let name = if counts[bi] > 1 { format!("{base} ({k})") } else { base };
        let nm = text(&name);
        let prod = w.e(format!("PRODUCT({nm},{nm},'',(#{pc}))"));
        let pdf = w.e(format!("PRODUCT_DEFINITION_FORMATION('','',#{prod})"));
        let pd = w.e(format!("PRODUCT_DEFINITION('design','',#{pdf},#{pdc})"));
        let pds = w.e(format!("PRODUCT_DEFINITION_SHAPE('','',#{pd})"));
        w.reset_occurrence(Place::identity());
        let origin = w.axis2([0.0; 3], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
        let rep_kind = if b.kind == BodyKind::Solid {
            "ADVANCED_BREP_SHAPE_REPRESENTATION"
        } else {
            "MANIFOLD_SURFACE_SHAPE_REPRESENTATION"
        };
        let rep = w.e(format!("{rep_kind}({nm},(#{item},#{origin}),#{ctx})"));
        w.e(format!("SHAPE_DEFINITION_REPRESENTATION(#{pds},#{rep})"));
    }
    if written == 0 {
        return Err("none of the bodies in this Parasolid file could be converted".into());
    }
    let mut step = String::new();
    step.push_str("ISO-10303-21;\nHEADER;\nFILE_DESCRIPTION(('Converted from Parasolid'),'2;1');\n");
    let _ = writeln!(step, "FILE_NAME({},'',(''),(''),'xt2step','mould-estimator','');", text(file_name));
    step.push_str("FILE_SCHEMA(('AUTOMOTIVE_DESIGN { 1 0 10303 214 1 1 1 1 }'));\nENDSEC;\nDATA;\n");
    step.push_str(&w.out);
    step.push_str("ENDSEC;\nEND-ISO-10303-21;\n");
    Ok(Converted { step, bodies: written, faces_written: w.written_faces, faces_skipped: w.skipped_faces })
}

// ---------------------------------------------------------------- WebAssembly interface

#[cfg(target_arch = "wasm32")]
mod wasm {
    use std::cell::RefCell;

    thread_local! {
        static OUT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    }

    #[no_mangle]
    pub extern "C" fn xt_alloc(len: usize) -> *mut u8 {
        let mut v = Vec::<u8>::with_capacity(len.max(1));
        let p = v.as_mut_ptr();
        std::mem::forget(v);
        p
    }

    /// # Safety
    /// `ptr` must come from `xt_alloc(len)`.
    #[no_mangle]
    pub unsafe extern "C" fn xt_free(ptr: *mut u8, len: usize) {
        drop(Vec::from_raw_parts(ptr, 0, len.max(1)));
    }

    /// Converts the bytes at `ptr`; returns 1 on success (output is STEP text)
    /// or 0 on failure (output is the error message).
    ///
    /// # Safety
    /// `ptr..ptr+len` must be readable memory written by the caller.
    #[no_mangle]
    pub unsafe extern "C" fn xt_convert(ptr: *const u8, len: usize) -> i32 {
        let bytes = std::slice::from_raw_parts(ptr, len);
        let (ok, out) = match super::convert(bytes, "") {
            Ok(c) => (1, format!("{}\n{}\n{}\n{}", c.bodies, c.faces_written, c.faces_skipped, c.step)),
            Err(e) => (0, e),
        };
        OUT.with(|o| *o.borrow_mut() = out.into_bytes());
        ok
    }

    #[no_mangle]
    pub extern "C" fn xt_out_ptr() -> *const u8 {
        OUT.with(|o| o.borrow().as_ptr())
    }

    #[no_mangle]
    pub extern "C" fn xt_out_len() -> usize {
        OUT.with(|o| o.borrow().len())
    }

    #[no_mangle]
    pub extern "C" fn xt_out_clear() {
        OUT.with(|o| *o.borrow_mut() = Vec::new());
    }
}
