# wreq-ruby

[![CI](https://github.com/SearchApi/wreq-ruby/actions/workflows/ci.yml/badge.svg)](https://github.com/SearchApi/wreq-ruby/actions/workflows/ci.yml)
![GitHub License](https://img.shields.io/github/license/SearchApi/wreq-ruby)
[![Gem Version](https://badge.fury.io/rb/wreq.svg)](https://rubygems.org/gems/wreq)

An easy and powerful Ruby HTTP client with advanced browser fingerprinting that accurately emulates **Chrome**, **Edge**, **Firefox**, **Safari**, **Opera**, and **OkHttp**, with precise **TLS/HTTP2** signatures, and powered by [wreq](https://github.com/0x676e67/wreq).

## Features

- Plain bodies, JSON, urlencoded
- Cookie Store
- Redirect Policy
- Original Headers
- Rotating Proxies
- Connection Pooling
- Streaming Transfers
- HTTPS via BoringSSL
- Free-Threaded Safety
- Automatic Decompression

## Installation

```bash
gem install wreq
```

Or add to your Gemfile:

```ruby
gem "wreq"
```

Pre-compiled native gems are available for:

- Linux (x86_64, aarch64)
- macOS (arm64)
- Windows (x86_64)

## Example

```ruby
require "wreq"

# Build a client
client = Wreq::Client.new(emulation: Wreq::Emulation.new(
  profile: Wreq::Profile::Chrome148,
  platform: Wreq::Platform::MacOS,
  http2: true,
  headers: true
))

# Use the API you're already familiar with
resp = client.get("https://tls.peet.ws/api/all")
puts resp.text
```

Additional learning resources include:

- [API Documentation](https://github.com/SearchApi/wreq-ruby/tree/main/lib)
- [Repository Tests](https://github.com/SearchApi/wreq-ruby/tree/main/test)
- [Repository Examples](https://github.com/SearchApi/wreq-ruby/tree/main/examples)

## Proxies

Pass a supported proxy URL to `proxy:` to route HTTP and HTTPS requests through
one proxy. Use `Wreq::Proxy` to select destinations, send proxy headers or
exclude hosts.

```ruby
require "wreq"

proxy = Wreq::Proxy.https(
  "http://proxy.example:8080",
  custom_http_headers: {"X-Route" => "reports"},
  exclusion: "internal.example, 192.168.0.0/16"
)

client = Wreq::Client.new(proxy: proxy)
client.get("https://example.com")          # Uses the HTTP proxy
client.get("https://api.internal.example") # Connects directly
```

`.http` and `.https` select the destination scheme. Use `.all` for both.
For proxy authentication, supply `username:` and `password:` together or set
`custom_http_auth:` to the full `Proxy-Authorization` value.

You can also pass a rule to `client.get(url, proxy: proxy)` or
`Wreq.get(url, proxy: proxy)`. If that rule skips a destination, the client's
proxy settings still apply. Use `Wreq::Client.new(no_proxy: true)` with a
per-request rule to connect directly whenever the rule does not match.

Check the proxy URL scheme before sending requests. An unsupported scheme
such as `htpt://` can be ignored even if the rule was created successfully,
so a request may connect directly. On `1.3.2.x`, use lowercase SOCKS schemes
such as `socks5://` and `socks5h://` to avoid the same behavior.

On `1.3.2.x`, the client omits `Proxy-Authorization` and custom proxy headers
when it forwards an `http://` request to a proxy over HTTP/2.
If the proxy requires these headers, set `http1_only: true` on the client
and omit `version:` on the request. A request with
`version: Wreq::Version::HTTP_2` overrides the client setting.
This limitation does not apply to HTTPS tunnels established with CONNECT.

## Browser Emulation

1. **HTTP/2 over TLS**

Due to the complexity of TLS encryption and the widespread adoption of HTTP/2, browser fingerprints such as **JA3**, **JA4**, and **Akamai** cannot be reliably emulated using simple fingerprint strings. Instead of parsing and emulating these string-based fingerprints, `wreq` provides fine-grained control over TLS and HTTP/2 extensions and settings for precise browser behavior emulation.

2. **Device Emulation**

Most browser device models share identical TLS and HTTP/2 configurations, differing only in the `User-Agent` string.

- <details>
  <summary>Available OS emulations</summary>

  | **OS**      | **Description**                |
  | ----------- | ------------------------------ |
  | **Windows** | Windows (any version)          |
  | **MacOS**   | macOS (any version)            |
  | **Linux**   | Linux (any distribution)       |
  | **Android** | Android (mobile)               |
  | **iOS**     | iOS (iPhone/iPad)              |

  </details>

<!-- Emulation profiles sourced from src/emulation.rs - keep in sync -->

- <details>
  <summary>Available browser emulations</summary>

  Edge 149–158 provide request-header presets for Windows, macOS, Linux, Android, and iOS.
  Their mobile User-Agent strings follow the format used by Edge 148.
  Firefox 153–160 provide Android and iPhone presets for `User-Agent` and `Accept-Language`.
  Both use the same TLS and HTTP/2 settings as the corresponding desktop Firefox preset.
  Opera 116–140 provide desktop request-header presets for Windows, macOS, and Linux.

  For iPhone Safari 26.6.2, use `Wreq::Profile::SafariIos26_6_2`.

  | **Browser** | **Versions** |
  | ----------- | ------------ |
  | **Chrome**  | `Chrome100`, `Chrome101`, `Chrome104`, `Chrome105`, `Chrome106`, `Chrome107`, `Chrome108`, `Chrome109`, `Chrome110`, `Chrome114`, `Chrome116`, `Chrome117`, `Chrome118`, `Chrome119`, `Chrome120`, `Chrome123`, `Chrome124`, `Chrome126`, `Chrome127`, `Chrome128`, `Chrome129`, `Chrome130`, `Chrome131`, `Chrome132`, `Chrome133`, `Chrome134`, `Chrome135`, `Chrome136`, `Chrome137`, `Chrome138`, `Chrome139`, `Chrome140`, `Chrome141`, `Chrome142`, `Chrome143`, `Chrome144`, `Chrome145`, `Chrome146`, `Chrome147`, `Chrome148`, `Chrome149`, `Chrome150`, `Chrome151`, `Chrome152`, `Chrome153`, `Chrome154`, `Chrome155`, `Chrome156`, `Chrome157`, `Chrome158`, `Chrome159` |
  | **Edge**    | `Edge101`, `Edge122`, `Edge127`, `Edge131`, `Edge134`–`Edge158` |
  | **Firefox** | `Firefox109`, `Firefox117`, `Firefox128`, `Firefox133`, `Firefox135`, `FirefoxPrivate135`, `FirefoxAndroid135`, `Firefox136`, `FirefoxPrivate136`, `Firefox139`, `Firefox142`, `Firefox143`, `Firefox144`, `Firefox145`, `Firefox146`, `Firefox147`, `Firefox148`, `Firefox149`, `Firefox150`, `Firefox151`, `Firefox152`, `Firefox153`–`Firefox160` |
  | **Safari**  | `Safari15_3`, `Safari15_5`, `Safari15_6_1`, `Safari16`, `Safari16_5`, `Safari17_0`, `Safari17_2_1`, `Safari17_4_1`, `Safari17_5`, `Safari17_6`, `Safari18`, `Safari18_2`, `Safari18_3`, `Safari18_3_1`, `Safari18_5`, `Safari26`, `Safari26_1`, `Safari26_2`, `SafariIos16_5`, `SafariIos17_2`, `SafariIos17_4_1`, `SafariIos18_1_1`, `SafariIos26`, `SafariIos26_2`, `SafariIos27_2`, `SafariIPad18`, `SafariIPad26`, `SafariIpad26_2` |
  | **OkHttp**  | `OkHttp3_9`, `OkHttp3_11`, `OkHttp3_13`, `OkHttp3_14`, `OkHttp4_9`, `OkHttp4_10`, `OkHttp4_12`, `OkHttp5` |
  | **Opera**   | `Opera116`–`Opera140` |

  Opera 132–140 use the corresponding Chromium desktop TLS and HTTP/2 defaults with Opera-branded request headers.

  For desktop Safari 27.0.1 and 27.2, use `Wreq::Profile::Safari27_0_1` and `Wreq::Profile::Safari27_2`, respectively.

  </details>

## Building

Install the BoringSSL build environment by referring to [boring](https://github.com/cloudflare/boring/blob/master/.github/workflows/ci.yml) and [boringssl](https://github.com/google/boringssl/blob/master/BUILDING.md#build-prerequisites).

```bash
# Prerequisites: Install build dependencies
# on ubuntu or debian
sudo apt install -y build-essential cmake perl pkg-config libclang-dev musl-tools git
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh

# Install dependencies
bundle install

# Option 1: Build source gem (requires compilation during install)
# This approach requires users to have Rust toolchain and build environment.
# Installation will show "Building native extensions. This could take a while..."
gem build wreq.gemspec
gem install wreq-*.gem

# Option 2: Build pre-compiled platform gem (recommended for distribution)
# This creates a platform-specific gem (e.g., wreq-0.1.0-arm64-darwin.gem)
# with pre-compiled binaries. Users can install quickly without build environment.
bundle exec rake compile
bundle exec rake native gem
gem install pkg/wreq-*.gem

# Development workflow
bundle exec rake compile    # Compile for development/testing
bundle exec rake test       # Run tests
bundle exec ruby examples/body.rb  # Run examples without installing
```

## License

Licensed under either of Apache License, Version 2.0 ([LICENSE](./LICENSE) or http://www.apache.org/licenses/LICENSE-2.0).

## Contributing

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in the work by you, as defined in the [Apache-2.0](./LICENSE) license, shall be licensed as above, without any additional terms or conditions.

## Maintained by

<a href="https://www.searchapi.io">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://www.searchapi.io/press/v2/svg/searchapi_logo_white_h.svg">
    <source media="(prefers-color-scheme: light)" srcset="https://www.searchapi.io/press/v2/svg/searchapi_logo_black_h.svg">
    <img alt="SearchAPI" src="https://www.searchapi.io/press/v2/svg/searchapi_logo_black_h.svg" height="40px" style="vertical-align: middle;">
  </picture>
</a>

[SearchApi](https://www.searchapi.io) - real-time low-latency SERP API with 100+ scrapers. Trusted by Fortune 500 and leading AI companies.
