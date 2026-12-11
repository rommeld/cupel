# Public TLS negotiation results

On 2026-12-11 UTC, OpenSSL 4.1.1 on macOS probed the following public endpoints over direct TCP
on port 443. Each probe used the hostname for both SNI and certificate verification. Each used
the [AWS-LC group offer](check-tls-negotiation.md#probe-from-the-sending-network) for Cupel's
locked rustls 0.23.48. No probe sent an HTTP request or used production credentials.

| Route | TLS peer | TLS version | Negotiated group | Result |
| --- | --- | --- | --- | --- |
| Anthropic | `api.anthropic.com` | 1.3 | `X25519MLKEM768` | Hybrid |
| Amazon Bedrock Runtime, `us-east-1` | `bedrock-runtime.us-east-1.amazonaws.com` | 1.3 | `X25519MLKEM768` | Hybrid |
| Fireworks | `api.fireworks.ai` | 1.3 | `X25519MLKEM768` | Hybrid |
| Google Gemini | `generativelanguage.googleapis.com` | 1.3 | `X25519MLKEM768` | Hybrid |
| OpenAI | `api.openai.com` | 1.3 | `X25519MLKEM768` | Hybrid |
| OpenAI Codex | `chatgpt.com` | 1.3 | `X25519MLKEM768` | Hybrid |
| OpenRouter | `openrouter.ai` | 1.3 | `X25519MLKEM768` | Hybrid |
| xAI | `api.x.ai` | 1.3 | `X25519MLKEM768` | Hybrid |
| Hosted Linear MCP | `mcp.linear.app` | 1.3 | `X25519MLKEM768` | Hybrid |

All nine public peers passed certificate verification and selected the hybrid group. The probes
observed no classical fallback. The peers used ECDSA or RSA handshake signatures, not post-quantum
signatures.

A separate handshake-only client built with the locked rustls and AWS-LC on macOS arm64 confirmed
the same TLS version and group for all nine peers.

## Hops without a result

| Hop | Status |
| --- | --- |
| Agent to a deployed MCP broker's reverse proxy | Unverified. `broker.example.net` in the setup guide is a placeholder, not a deployed hostname. |
| Reverse proxy to broker in the documented setup | No TLS. The proxy forwards to the broker over loopback HTTP. |
| Broker to its hosted MCP server | Unverified from broker egress. The direct Linear result does not cover this hop. |
| Custom provider gateways, other Bedrock regions, private endpoints, or other hosted MCP registrations | Unverified. The public probes did not cover deployment-specific endpoints or TLS-terminating proxies. |
