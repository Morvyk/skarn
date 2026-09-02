//! Matrix helpers replicating the exact rendering math of Smithay's GL renderer.
//!
//! Smithay's `GlesRenderer` expresses the output projection and the texture-coordinate
//! matrix with `cgmath::Matrix3` (column-major). This module re-implements the tiny subset we
//! need so the Vulkan renderer produces pixel-identical placement and sampling without adding
//! a dependency.
//!
//! Conventions (identical to cgmath): [`Mat3`] stores columns, `m.0[col][row]`; a point
//! `(x, y)` is the vector `(x, y, 1)`; `a * b` applies `b` first.

use std::ops::Mul;

use smithay::utils::{Buffer as BufferCoord, Physical, Rectangle, Size, Transform};

/// A column-major 3x3 matrix (`self.0[column][row]`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mat3(pub [[f32; 3]; 3]);

impl Mat3 {
    /// The identity matrix.
    pub const IDENTITY: Mat3 = Mat3([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]);

    /// Builds a matrix from its elements in cgmath `Matrix3::new` order (column by column).
    #[allow(clippy::too_many_arguments)]
    pub const fn new(
        c0r0: f32,
        c0r1: f32,
        c0r2: f32,
        c1r0: f32,
        c1r1: f32,
        c1r2: f32,
        c2r0: f32,
        c2r1: f32,
        c2r2: f32,
    ) -> Mat3 {
        Mat3([[c0r0, c0r1, c0r2], [c1r0, c1r1, c1r2], [c2r0, c2r1, c2r2]])
    }

    /// A translation by `(x, y)`.
    pub const fn translation(x: f32, y: f32) -> Mat3 {
        Mat3([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [x, y, 1.0]])
    }

    /// A non-uniform scale by `(x, y)`.
    pub const fn scale(x: f32, y: f32) -> Mat3 {
        Mat3([[x, 0.0, 0.0], [0.0, y, 0.0], [0.0, 0.0, 1.0]])
    }

    /// Applies the matrix to the point `(x, y, 1)` and returns `(x', y')`.
    pub fn apply(&self, x: f32, y: f32) -> (f32, f32) {
        let m = &self.0;
        (
            m[0][0] * x + m[1][0] * y + m[2][0],
            m[0][1] * x + m[1][1] * y + m[2][1],
        )
    }

    /// The rotation/reflection matrix of a [`Transform`], identical to
    /// `smithay::utils::Transform::matrix`.
    pub fn transform(transform: Transform) -> Mat3 {
        match transform {
            Transform::Normal => Mat3::new(1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0),
            Transform::_90 => Mat3::new(0.0, -1.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0),
            Transform::_180 => Mat3::new(-1.0, 0.0, 0.0, 0.0, -1.0, 0.0, 0.0, 0.0, 1.0),
            Transform::_270 => Mat3::new(0.0, 1.0, 0.0, -1.0, 0.0, 0.0, 0.0, 0.0, 1.0),
            Transform::Flipped => Mat3::new(-1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0),
            Transform::Flipped90 => Mat3::new(0.0, 1.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0),
            Transform::Flipped180 => Mat3::new(1.0, 0.0, 0.0, 0.0, -1.0, 0.0, 0.0, 0.0, 1.0),
            Transform::Flipped270 => Mat3::new(0.0, -1.0, 0.0, -1.0, 0.0, 0.0, 0.0, 0.0, 1.0),
        }
    }

    /// Expands the affine 2D matrix into a column-major `mat4` for the vertex shader.
    pub fn to_mat4(self) -> [f32; 16] {
        let m = self.0;
        [
            m[0][0], m[0][1], 0.0, 0.0, // column 0
            m[1][0], m[1][1], 0.0, 0.0, // column 1
            0.0, 0.0, 1.0, 0.0, // column 2
            m[2][0], m[2][1], 0.0, 1.0, // column 3
        ]
    }
}

impl Mul for Mat3 {
    type Output = Mat3;

    fn mul(self, rhs: Mat3) -> Mat3 {
        let a = &self.0;
        let b = &rhs.0;
        let mut out = [[0.0f32; 3]; 3];
        for (col, out_col) in out.iter_mut().enumerate() {
            for (row, value) in out_col.iter_mut().enumerate() {
                *value = a[0][row] * b[col][0] + a[1][row] * b[col][1] + a[2][row] * b[col][2];
            }
        }
        Mat3(out)
    }
}

/// Swaps width and height for the 90/270 degree transforms, as `GlesRenderer::render` does
/// before building the projection.
pub fn output_size_for_transform(
    mut output_size: Size<i32, Physical>,
    transform: Transform,
) -> Size<i32, Physical> {
    if let Transform::_90 | Transform::_270 | Transform::Flipped90 | Transform::Flipped270 = transform {
        std::mem::swap(&mut output_size.w, &mut output_size.h);
    }
    output_size
}

/// The projection from output pixel space (size already swapped for 90/270 transforms, y down)
/// to clip space, exactly as `GlesRenderer::render` builds it:
/// `flip180 * transform.matrix() * ortho`.
///
/// Both GL and Vulkan map NDC `y = -1` to memory row 0 of the render target (GL calls it the
/// bottom row, Vulkan the top row, but a dma-buf has one memory layout that scanout reads top
/// down). The GL projection sends output row 0 to NDC `y = -1`, which is exactly what a
/// positive-height Vulkan viewport needs, so the matrix is used verbatim, `flip180` included.
pub fn projection(output_size: Size<i32, Physical>, transform: Transform) -> Mat3 {
    // replicate glOrtho(0, width, 0, height, 1, 1)
    let x = 2.0 / (output_size.w as f32);
    let y = 2.0 / (output_size.h as f32);
    let mut renderer = Mat3::IDENTITY;
    // rotation & reflection (identity in gles, kept for fidelity)
    renderer.0[0][0] = x;
    renderer.0[1][0] = 0.0;
    renderer.0[0][1] = 0.0;
    renderer.0[1][1] = -y;
    // translation
    renderer.0[2][0] = -(1.0f32.copysign(renderer.0[0][0] + renderer.0[1][0]));
    renderer.0[2][1] = -(1.0f32.copysign(renderer.0[0][1] + renderer.0[1][1]));

    let flip180 = Mat3::new(1.0, 0.0, 0.0, 0.0, -1.0, 0.0, 0.0, 0.0, 1.0);
    flip180 * Mat3::transform(transform) * renderer
}

/// Builds the matrix mapping destination-local pixel coordinates (`0..dest.size`) to
/// normalised texture coordinates, honouring the source crop and the buffer transform.
///
/// Verbatim port of `GlesRenderer::build_texture_mat`.
pub fn build_texture_mat(
    src: Rectangle<f64, BufferCoord>,
    dest: Rectangle<i32, Physical>,
    texture: Size<i32, BufferCoord>,
    transform: Transform,
) -> Mat3 {
    let dst_src_size = transform.transform_size(src.size);
    let scale = dst_src_size.to_f64() / dest.size.to_f64();

    let mut tex_mat = Mat3::IDENTITY;

    // first bring the damage into src scale
    tex_mat = Mat3::scale(scale.x as f32, scale.y as f32) * tex_mat;

    // then compensate for the texture transform
    let transform_mat = Mat3::transform(transform);
    let translation = match transform {
        Transform::Normal => Mat3::IDENTITY,
        Transform::_90 => Mat3::translation(0f32, dst_src_size.w as f32),
        Transform::_180 => Mat3::translation(dst_src_size.w as f32, dst_src_size.h as f32),
        Transform::_270 => Mat3::translation(dst_src_size.h as f32, 0f32),
        Transform::Flipped => Mat3::translation(dst_src_size.w as f32, 0f32),
        Transform::Flipped90 => Mat3::IDENTITY,
        Transform::Flipped180 => Mat3::translation(0f32, dst_src_size.h as f32),
        Transform::Flipped270 => Mat3::translation(dst_src_size.h as f32, dst_src_size.w as f32),
    };
    tex_mat = transform_mat * tex_mat;
    tex_mat = translation * tex_mat;

    // now we can add the src crop loc, the size already done implicit by the src size
    tex_mat = Mat3::translation(src.loc.x as f32, src.loc.y as f32) * tex_mat;

    // at last we have to normalize the values for UV space
    tex_mat = Mat3::scale(
        (1.0f64 / texture.w as f64) as f32,
        (1.0f64 / texture.h as f64) as f32,
    ) * tex_mat;

    tex_mat
}

/// Flips texture coordinates vertically (`v' = 1 - v`), used for `Y_INVERT` dma-bufs and
/// memory imports flagged as bottom-up.
pub const fn flip_v() -> Mat3 {
    Mat3::new(1.0, 0.0, 0.0, 0.0, -1.0, 0.0, 0.0, 1.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_close(actual: (f32, f32), expected: (f32, f32)) {
        assert!(
            (actual.0 - expected.0).abs() < 1e-5 && (actual.1 - expected.1).abs() < 1e-5,
            "expected {expected:?}, got {actual:?}"
        );
    }

    fn corners(dest: Rectangle<i32, Physical>) -> [(f32, f32); 4] {
        let (w, h) = (dest.size.w as f32, dest.size.h as f32);
        [(0.0, 0.0), (w, 0.0), (w, h), (0.0, h)]
    }

    fn check_texture_mat(
        src: Rectangle<f64, BufferCoord>,
        dest: Rectangle<i32, Physical>,
        texture: Size<i32, BufferCoord>,
        transform: Transform,
        expected: [(f32, f32); 4],
    ) {
        let tex_mat = build_texture_mat(src, dest, texture, transform);
        for (corner, want) in corners(dest).into_iter().zip(expected) {
            assert_close(tex_mat.apply(corner.0, corner.1), want);
        }
    }

    // The following test vectors are copied from smithay's gles renderer tests
    // (top-left, top-right, bottom-right, bottom-left of `dest`).

    #[test]
    fn texture_normal_double_size() {
        check_texture_mat(
            Rectangle::from_size((1000f64, 500f64).into()),
            Rectangle::new((442, 144).into(), (500, 250).into()),
            Size::from((1000, 500)),
            Transform::Normal,
            [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)],
        );
    }

    #[test]
    fn texture_scaler_crop() {
        check_texture_mat(
            Rectangle::new((42.5f64, 50.5f64).into(), (110f64, 154f64).into()),
            Rectangle::new((813, 214).into(), (55, 77).into()),
            Size::from((842, 674)),
            Transform::Normal,
            [
                (0.05047506, 0.07492582),
                (0.1811164, 0.07492582),
                (0.1811164, 0.30341247),
                (0.05047506, 0.30341247),
            ],
        );
    }

    #[test]
    fn texture_normal() {
        check_texture_mat(
            Rectangle::from_size((500f64, 250f64).into()),
            Rectangle::new((442, 144).into(), (500, 250).into()),
            Size::from((500, 250)),
            Transform::Normal,
            [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)],
        );
    }

    #[test]
    fn texture_flipped() {
        check_texture_mat(
            Rectangle::from_size((500f64, 250f64).into()),
            Rectangle::new((442, 144).into(), (500, 250).into()),
            Size::from((500, 250)),
            Transform::Flipped,
            [(1.0, 0.0), (0.0, 0.0), (0.0, 1.0), (1.0, 1.0)],
        );
    }

    #[test]
    fn texture_90() {
        check_texture_mat(
            Rectangle::from_size((250f64, 500f64).into()),
            Rectangle::new((442, 144).into(), (500, 250).into()),
            Size::from((250, 500)),
            Transform::_90,
            [(0.0, 1.0), (0.0, 0.0), (1.0, 0.0), (1.0, 1.0)],
        );
    }

    #[test]
    fn texture_180() {
        check_texture_mat(
            Rectangle::from_size((500f64, 250f64).into()),
            Rectangle::new((442, 144).into(), (500, 250).into()),
            Size::from((500, 250)),
            Transform::_180,
            [(1.0, 1.0), (0.0, 1.0), (0.0, 0.0), (1.0, 0.0)],
        );
    }

    #[test]
    fn texture_270() {
        check_texture_mat(
            Rectangle::from_size((250f64, 500f64).into()),
            Rectangle::new((442, 144).into(), (500, 250).into()),
            Size::from((250, 500)),
            Transform::_270,
            [(1.0, 0.0), (1.0, 1.0), (0.0, 1.0), (0.0, 0.0)],
        );
    }

    #[test]
    fn texture_flipped_90() {
        check_texture_mat(
            Rectangle::from_size((250f64, 500f64).into()),
            Rectangle::new((442, 144).into(), (500, 250).into()),
            Size::from((250, 500)),
            Transform::Flipped90,
            [(0.0, 0.0), (0.0, 1.0), (1.0, 1.0), (1.0, 0.0)],
        );
    }

    #[test]
    fn texture_flipped_180() {
        check_texture_mat(
            Rectangle::from_size((500f64, 250f64).into()),
            Rectangle::new((442, 144).into(), (500, 250).into()),
            Size::from((500, 250)),
            Transform::Flipped180,
            [(0.0, 1.0), (1.0, 1.0), (1.0, 0.0), (0.0, 0.0)],
        );
    }

    #[test]
    fn texture_flipped_270() {
        check_texture_mat(
            Rectangle::from_size((250f64, 500f64).into()),
            Rectangle::new((442, 144).into(), (500, 250).into()),
            Size::from((250, 500)),
            Transform::Flipped270,
            [(1.0, 1.0), (1.0, 0.0), (0.0, 0.0), (0.0, 1.0)],
        );
    }

    #[test]
    fn flip_v_inverts_texture_rows() {
        let m = flip_v() * build_texture_mat(
            Rectangle::from_size((500f64, 250f64).into()),
            Rectangle::new((0, 0).into(), (500, 250).into()),
            Size::from((500, 250)),
            Transform::Normal,
        );
        assert_close(m.apply(0.0, 0.0), (0.0, 1.0));
        assert_close(m.apply(500.0, 250.0), (1.0, 0.0));
    }

    /// Expected clip-space corners for the four corners of the (post-swap) output space:
    /// top-left, top-right, bottom-right, bottom-left. Derived from
    /// `flip180 * transform.matrix() * ortho` in `GlesRenderer::render`.
    fn check_projection(transform: Transform, expected: [(f32, f32); 4]) {
        let output: Size<i32, Physical> = Size::from((1920, 1080));
        let size = output_size_for_transform(output, transform);
        let p = projection(size, transform);
        let (w, h) = (size.w as f32, size.h as f32);
        for (corner, want) in [(0.0, 0.0), (w, 0.0), (w, h), (0.0, h)].into_iter().zip(expected) {
            assert_close(p.apply(corner.0, corner.1), want);
        }
    }

    #[test]
    fn projection_normal() {
        // output row 0 -> NDC y = -1 (memory row 0)
        check_projection(Transform::Normal, [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)]);
    }

    #[test]
    fn projection_90() {
        check_projection(Transform::_90, [(1.0, -1.0), (1.0, 1.0), (-1.0, 1.0), (-1.0, -1.0)]);
    }

    #[test]
    fn projection_180() {
        check_projection(Transform::_180, [(1.0, 1.0), (-1.0, 1.0), (-1.0, -1.0), (1.0, -1.0)]);
    }

    #[test]
    fn projection_270() {
        check_projection(Transform::_270, [(-1.0, 1.0), (-1.0, -1.0), (1.0, -1.0), (1.0, 1.0)]);
    }

    #[test]
    fn projection_flipped() {
        check_projection(Transform::Flipped, [(1.0, -1.0), (-1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)]);
    }

    #[test]
    fn projection_flipped_90() {
        check_projection(Transform::Flipped90, [(1.0, 1.0), (1.0, -1.0), (-1.0, -1.0), (-1.0, 1.0)]);
    }

    #[test]
    fn projection_flipped_180() {
        check_projection(Transform::Flipped180, [(-1.0, 1.0), (1.0, 1.0), (1.0, -1.0), (-1.0, -1.0)]);
    }

    #[test]
    fn projection_flipped_270() {
        check_projection(Transform::Flipped270, [(-1.0, -1.0), (-1.0, 1.0), (1.0, 1.0), (1.0, -1.0)]);
    }

    #[test]
    fn projection_swaps_size_for_rotations() {
        let output: Size<i32, Physical> = Size::from((1920, 1080));
        assert_eq!(output_size_for_transform(output, Transform::_90), Size::from((1080, 1920)));
        assert_eq!(output_size_for_transform(output, Transform::Flipped180), output);
    }

    #[test]
    fn mat3_mul_matches_cgmath_order() {
        let t = Mat3::translation(10.0, 20.0);
        let s = Mat3::scale(2.0, 3.0);
        // (t * s) applies s first
        assert_close((t * s).apply(1.0, 1.0), (12.0, 23.0));
        assert_close((s * t).apply(1.0, 1.0), (22.0, 63.0));
    }
}
