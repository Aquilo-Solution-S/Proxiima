//! Vectors as Qdrant compares them.

/// `values` scaled to unit length, the zero vector kept zero.
///
/// Qdrant normalizes a cosine vector in `f32`, where the squared norm of a
/// vector near `f32::MAX` overflows and that of a subnormal one underflows
/// to zero. Scaling by the largest magnitude first and summing in `f64`
/// keeps every finite vector's direction, so it compares as the reference
/// index does.
pub(crate) fn normalize_for_cosine(values: &[f32]) -> Vec<f32> {
    let scale = values
        .iter()
        .map(|value| f64::from(value.abs()))
        .fold(0.0, f64::max);
    if scale == 0.0 {
        return vec![0.0; values.len()];
    }
    let norm = values
        .iter()
        .map(|value| (f64::from(*value) / scale).powi(2))
        .sum::<f64>()
        .sqrt();
    values
        .iter()
        .map(|value| {
            // A unit vector's components are in `-1..=1`.
            #[allow(clippy::cast_possible_truncation)]
            let unit = (f64::from(*value) / scale / norm) as f32;
            unit
        })
        .collect()
}

/// The cosine of `a` and `b`, summed in `f64` as the reference index sums
/// it; a zero vector scores zero. A search scores the query and each chunk
/// as they were given, never scaled to unit length first.
///
/// Qdrant sums a cosine in `f32`, in whatever order its SIMD lanes take:
/// beside two terms that cancel, a small positive one may be lost there,
/// and a memory whose cosine is positive would score zero. Components
/// scaled to unit length in `f32` are rounded: two vectors whose cosine is
/// exactly zero may then score above it.
pub(crate) fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let (mut dot, mut aa, mut bb) = (0.0_f64, 0.0_f64, 0.0_f64);
    for (x, y) in a.iter().zip(b) {
        let (x, y) = (f64::from(*x), f64::from(*y));
        dot += x * y;
        aa += x * x;
        bb += y * y;
    }
    let cosine = dot / (aa.sqrt() * bb.sqrt());
    if cosine.is_nan() {
        return 0.0;
    }
    // A cosine is in `-1..=1`, give or take rounding.
    #[allow(clippy::cast_possible_truncation)]
    let cosine = cosine as f32;
    cosine
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cosine_keeps_a_term_that_cancelling_ones_would_hide_in_f32() {
        let query = normalize_for_cosine(&[1.0, 1.0, 1.0]);
        let faint = normalize_for_cosine(&[1.0, 1e-9, -1.0]);
        // The faint term is lost beside the first, and the other cancels it.
        let summed_in_f32 = query[0] * faint[0] + query[1] * faint[1] + query[2] * faint[2];
        assert!(summed_in_f32.abs() < f32::MIN_POSITIVE, "{summed_in_f32}");
        let score = cosine(&query, &faint);
        assert!(score > 0.0 && score < 1e-9, "{score}");
        assert!((cosine(&[3.0, 4.0], &[3.0, 4.0]) - 1.0).abs() < f32::EPSILON);
        assert!((cosine(&[1.0, 0.0], &[-2.0, 0.0]) + 1.0).abs() < f32::EPSILON);
        assert!(cosine(&[1.0, 0.0], &[0.0, 0.0]).abs() < f32::EPSILON);
    }

    #[test]
    fn an_exact_zero_stays_zero_only_unscaled() {
        let (query, orthogonal) = ([1.0, 1.0, 1.0], [4.0, 1.0, -5.0]);
        assert_eq!(cosine(&query, &orthogonal).to_bits(), 0.0_f32.to_bits());
        let scaled = cosine(
            &normalize_for_cosine(&query),
            &normalize_for_cosine(&orthogonal),
        );
        assert!(scaled > 0.0, "{scaled}");
    }

    fn length(values: &[f32]) -> f64 {
        values
            .iter()
            .map(|value| f64::from(*value).powi(2))
            .sum::<f64>()
            .sqrt()
    }

    #[test]
    fn every_finite_vector_keeps_its_direction_at_unit_length() {
        let cases: [&[f32]; 5] = [
            &[3.0, 4.0],
            &[f32::MAX, f32::MAX, 0.0],
            &[1e-40, 0.0, -1e-40],
            &[f32::MIN_POSITIVE, 0.0],
            &[-2.0, 0.0, 0.0],
        ];
        for values in cases {
            let unit = normalize_for_cosine(values);
            assert!((length(&unit) - 1.0).abs() < 1e-6, "{values:?} -> {unit:?}");
            for (value, scaled) in values.iter().zip(&unit) {
                assert_eq!(value.signum(), scaled.signum(), "{values:?}");
                assert_eq!(*value == 0.0, *scaled == 0.0, "{values:?}");
            }
        }
        assert_eq!(normalize_for_cosine(&[3.0, 4.0]), [0.6, 0.8]);
        assert_eq!(normalize_for_cosine(&[f32::MAX, 0.0]), [1.0, 0.0]);
        assert_eq!(normalize_for_cosine(&[1e-40, 0.0]), [1.0, 0.0]);
    }

    #[test]
    fn the_zero_vector_stays_zero() {
        assert_eq!(normalize_for_cosine(&[0.0, -0.0, 0.0]), [0.0; 3]);
        assert!(normalize_for_cosine(&[]).is_empty());
    }
}
