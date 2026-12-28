# MAN-776: Check requested SoapySDR rates before opening a receiver

## Decision

A SoapySDR `rate_hz` must be 93.75 Hz times a power of two with at least four channels. Configuration loading and command-line source resolution check the requested native rate and any `capture_rate_hz` together. An unsupported rate reports the nearest accepted rates and explains power-of-two decimation. This check is in one function so MAN-777 can relax the policy when off-table resampling is implemented.

The receiver may negotiate another rate. The existing post-open decimator and channelizer checks remain the authority on the actual rate. File input keeps its channelizer diagnostic.

## Operator example

The Raspberry Pi guide requests 1,536,000 Hz from the RTL-SDR and decimates to 192,000 Hz. The upstream SoapyRTLSDR driver advertises the native rate. This example has not been verified with a physical receiver in this phase. The guide's TOML and standalone command are checked without hardware by `raspberry_pi_soapy_rate_examples_load`.

## Verification

The CLI tests cover invalid native and capture rates, configuration and flag paths, and the unchanged file-input error. The release smoke test uses the accepted native rate to reach its device-module check. No RTL-SDR probe or live stream was run.
