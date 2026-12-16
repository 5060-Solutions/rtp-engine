//! Choose the microphone period at stream setup. A 1,024-sample callback at
//! 48 kHz spans more than one 20 ms packet. That periodically emits two
//! encoded frames at once, leaving no time for an asynchronous capture filter.

use cpal::{BufferSize, Error, ErrorKind, StreamConfig, SupportedBufferSize};

pub(super) fn open<S>(
    config: StreamConfig,
    supported: SupportedBufferSize,
    mut build: impl FnMut(StreamConfig) -> Result<S, Error>,
) -> Result<S, Error> {
    // Ask for 10 ms in device frames. The host can round the request.
    // Keep packetization, timestamps and the playback device unchanged.
    let frames = config.sample_rate / 100;
    if let SupportedBufferSize::Range { min, max } = supported
        && frames > 0
        && (min..=max).contains(&frames)
    {
        match build(StreamConfig {
            buffer_size: BufferSize::Fixed(frames),
            ..config
        }) {
            Ok(stream) => return Ok(stream),
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::InvalidInput
                        | ErrorKind::UnsupportedConfig
                        | ErrorKind::UnsupportedOperation
                        | ErrorKind::BackendError
                        | ErrorKind::Other
                ) =>
            {
                log::warn!(
                    "Audio TX: {frames}-frame period unavailable ({err}), trying device default"
                );
            }
            Err(err) => return Err(err),
        }
    }
    build(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(rate: u32) -> StreamConfig {
        StreamConfig {
            channels: 1,
            sample_rate: rate,
            buffer_size: BufferSize::Default,
        }
    }
    const RANGE: SupportedBufferSize = SupportedBufferSize::Range { min: 64, max: 2048 };

    #[test]
    fn use_ten_ms_at_the_device_rate_without_opening_a_second_stream() {
        for (rate, expected) in [(8_000, 80), (16_000, 160), (44_100, 441), (48_000, 480)] {
            let mut attempts = Vec::new();
            let selected = open(config(rate), RANGE, |cfg| {
                attempts.push(cfg);
                Ok(cfg)
            })
            .unwrap();
            assert_eq!(attempts, [selected]);
            assert_eq!(selected.sample_rate, rate);
            assert_eq!(selected.channels, 1);
            assert_eq!(selected.buffer_size, BufferSize::Fixed(expected));
        }
    }

    #[test]
    fn leave_unknown_or_unsupported_periods_at_default() {
        for supported in [
            SupportedBufferSize::Unknown,
            SupportedBufferSize::Range {
                min: 512,
                max: 2048,
            },
            SupportedBufferSize::Range { min: 32, max: 256 },
        ] {
            assert_eq!(open(config(48_000), supported, Ok).unwrap(), config(48_000));
        }
    }

    #[test]
    fn rejected_period_retries_once_with_original_config() {
        let mut attempts = Vec::new();
        let cfg = config(48_000);
        let selected = open(cfg, RANGE, |c| {
            attempts.push(c.buffer_size);
            match c.buffer_size {
                BufferSize::Default => Ok(c),
                BufferSize::Fixed(_) => Err(Error::new(ErrorKind::UnsupportedConfig)),
            }
        })
        .unwrap();
        assert_eq!(selected, cfg);
        assert_eq!(attempts, [BufferSize::Fixed(480), BufferSize::Default]);

        let mut failures = 0;
        let result: Result<(), _> = open(cfg, RANGE, |_| {
            failures += 1;
            Err(Error::new(ErrorKind::BackendError))
        });
        assert_eq!(failures, 2);
        assert_eq!(result.unwrap_err().kind(), ErrorKind::BackendError);
    }

    #[test]
    fn no_retry_on_unavailable_or_denied_device() {
        for reason in [
            ErrorKind::PermissionDenied,
            ErrorKind::DeviceBusy,
            ErrorKind::DeviceNotAvailable,
        ] {
            let mut attempts = 0;
            let result: Result<(), _> = open(config(48_000), RANGE, |_| {
                attempts += 1;
                Err(Error::new(reason))
            });
            assert_eq!(attempts, 1);
            assert_eq!(result.unwrap_err().kind(), reason);
        }
    }
}
