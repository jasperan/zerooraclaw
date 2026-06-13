//! Oracle AI Vector Search helpers.
//!
//! Distance-to-similarity conversion for results returned by
//! `VECTOR_DISTANCE()`.

/// Convert a cosine distance (0.0 = identical, 2.0 = opposite) to a similarity
/// score in the range `[0.0, 1.0]`.
///
/// Formula: `max(1.0 - distance, 0.0)`
pub fn similarity_from_distance(distance: f64) -> f64 {
    (1.0 - distance).max(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn similarity_identical() {
        assert!((similarity_from_distance(0.0) - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn similarity_half() {
        assert!((similarity_from_distance(0.5) - 0.5).abs() < f64::EPSILON);
    }

    #[test]
    fn similarity_opposite() {
        assert!((similarity_from_distance(1.0) - 0.0).abs() < f64::EPSILON);
    }

    #[test]
    fn similarity_clamps_negative() {
        // distance > 1.0 should still return 0.0 (clamped)
        assert!((similarity_from_distance(1.5) - 0.0).abs() < f64::EPSILON);
        assert!((similarity_from_distance(2.0) - 0.0).abs() < f64::EPSILON);
    }
}
