//! Minimal runtime-independent stream limits and configuration.

/// Validated limits advertised by one SnailXR endpoint.
///
/// This M1 type contains only transport- and codec-neutral limits. Codec,
/// feature, and discrete refresh-rate negotiation belong to `snail-protocol`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Capabilities {
    max_width_pixels: u32,
    max_height_pixels: u32,
    max_refresh_rate_millihz: u32,
    max_bitrate_bps: u64,
}

impl Capabilities {
    /// Creates a validated set of endpoint limits.
    pub const fn new(
        max_width_pixels: u32,
        max_height_pixels: u32,
        max_refresh_rate_millihz: u32,
        max_bitrate_bps: u64,
    ) -> Result<Self, ConfigurationError> {
        if let Err(error) = validate_nonzero(
            max_width_pixels,
            max_height_pixels,
            max_refresh_rate_millihz,
            max_bitrate_bps,
        ) {
            return Err(error);
        }

        Ok(Self {
            max_width_pixels,
            max_height_pixels,
            max_refresh_rate_millihz,
            max_bitrate_bps,
        })
    }

    /// Maximum encoded-frame width in pixels.
    pub const fn max_width_pixels(self) -> u32 {
        self.max_width_pixels
    }

    /// Maximum encoded-frame height in pixels.
    pub const fn max_height_pixels(self) -> u32 {
        self.max_height_pixels
    }

    /// Maximum refresh rate in millihertz.
    pub const fn max_refresh_rate_millihz(self) -> u32 {
        self.max_refresh_rate_millihz
    }

    /// Maximum target video bitrate in bits per second.
    pub const fn max_bitrate_bps(self) -> u64 {
        self.max_bitrate_bps
    }

    /// Checks the numeric limits of a candidate configuration.
    ///
    /// Passing this check does not imply support for a future codec, image
    /// layout, or exact refresh-rate mode; those require protocol negotiation.
    pub const fn supports(self, configuration: StreamConfiguration) -> bool {
        configuration.width_pixels <= self.max_width_pixels
            && configuration.height_pixels <= self.max_height_pixels
            && configuration.refresh_rate_millihz <= self.max_refresh_rate_millihz
            && configuration.bitrate_bps <= self.max_bitrate_bps
    }
}

/// Validated numeric settings for one encoded stream.
///
/// Width and height describe the complete encoded image. Stereo packing,
/// per-view rectangles, codec, and image format are intentionally deferred to
/// the protocol/media milestones and must be negotiated before real streaming.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StreamConfiguration {
    width_pixels: u32,
    height_pixels: u32,
    refresh_rate_millihz: u32,
    bitrate_bps: u64,
}

impl StreamConfiguration {
    /// Creates a configuration whose dimensions, rate, and bitrate are nonzero.
    pub const fn new(
        width_pixels: u32,
        height_pixels: u32,
        refresh_rate_millihz: u32,
        bitrate_bps: u64,
    ) -> Result<Self, ConfigurationError> {
        if let Err(error) = validate_nonzero(
            width_pixels,
            height_pixels,
            refresh_rate_millihz,
            bitrate_bps,
        ) {
            return Err(error);
        }

        Ok(Self {
            width_pixels,
            height_pixels,
            refresh_rate_millihz,
            bitrate_bps,
        })
    }

    /// Complete encoded-frame width in pixels.
    pub const fn width_pixels(self) -> u32 {
        self.width_pixels
    }

    /// Complete encoded-frame height in pixels.
    pub const fn height_pixels(self) -> u32 {
        self.height_pixels
    }

    /// Requested refresh rate in millihertz.
    pub const fn refresh_rate_millihz(self) -> u32 {
        self.refresh_rate_millihz
    }

    /// Requested target video bitrate in bits per second.
    pub const fn bitrate_bps(self) -> u64 {
        self.bitrate_bps
    }
}

const fn validate_nonzero(
    width_pixels: u32,
    height_pixels: u32,
    refresh_rate_millihz: u32,
    bitrate_bps: u64,
) -> Result<(), ConfigurationError> {
    if width_pixels == 0 {
        Err(ConfigurationError::ZeroWidth)
    } else if height_pixels == 0 {
        Err(ConfigurationError::ZeroHeight)
    } else if refresh_rate_millihz == 0 {
        Err(ConfigurationError::ZeroRefreshRate)
    } else if bitrate_bps == 0 {
        Err(ConfigurationError::ZeroBitrate)
    } else {
        Ok(())
    }
}

/// Invalid numeric configuration supplied to a core value constructor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConfigurationError {
    /// Encoded width was zero pixels.
    ZeroWidth,
    /// Encoded height was zero pixels.
    ZeroHeight,
    /// Refresh rate was zero millihertz.
    ZeroRefreshRate,
    /// Target bitrate was zero bits per second.
    ZeroBitrate,
}

impl core::fmt::Display for ConfigurationError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let message = match self {
            Self::ZeroWidth => "stream width must be nonzero",
            Self::ZeroHeight => "stream height must be nonzero",
            Self::ZeroRefreshRate => "stream refresh rate must be nonzero",
            Self::ZeroBitrate => "stream bitrate must be nonzero",
        };
        formatter.write_str(message)
    }
}

impl std::error::Error for ConfigurationError {}

#[cfg(test)]
mod tests {
    use super::{Capabilities, ConfigurationError, StreamConfiguration};

    #[test]
    fn zero_values_are_rejected_at_the_core_boundary() {
        assert_eq!(
            StreamConfiguration::new(0, 1_920, 90_000, 50_000_000),
            Err(ConfigurationError::ZeroWidth)
        );
        assert_eq!(
            Capabilities::new(3_840, 2_160, 90_000, 0),
            Err(ConfigurationError::ZeroBitrate)
        );
    }

    #[test]
    fn capability_check_covers_all_numeric_limits() {
        let capabilities = Capabilities::new(4_096, 2_160, 120_000, 100_000_000)
            .expect("nonzero capability limits must be valid");
        let supported = StreamConfiguration::new(3_840, 2_160, 90_000, 80_000_000)
            .expect("nonzero stream configuration must be valid");
        let too_wide = StreamConfiguration::new(4_097, 2_160, 90_000, 80_000_000)
            .expect("nonzero stream configuration must be valid");

        assert!(capabilities.supports(supported));
        assert!(!capabilities.supports(too_wide));
    }
}
