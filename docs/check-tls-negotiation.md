# Check TLS negotiation on a deployed route

Use this check for HTTPS inference and hosted MCP. Local stdio MCP has no TLS hop.
See the [public endpoint results](tls-negotiation-results.md) for the initial measurements.

## Identify each hop

1. List the hostnames and ports your deployment uses. Include provider base URL overrides,
   the active Bedrock region or private endpoint, and the hosted MCP registrations.
2. Record a separate row for each TLS connection. If a proxy terminates TLS and opens a new
   connection, check both sides. A successful handshake at the edge says nothing about the
   connection to the origin.
3. For a [Cupel MCP broker](mcp-run.md#run-a-separate-broker), check the agent to the reverse
   proxy and the broker to the hosted MCP server. Record the documented reverse proxy to broker
   hop as plaintext loopback HTTP if it still uses `127.0.0.1:9784`. If your proxy uses a separate
   TLS backend, check that connection too.

## Probe from the sending network

Use OpenSSL 4.1 or later. Run the command from the same egress network as the client for that
hop. Use the deployed server name for SNI and hostname verification. For a private trust root,
add `-verifyCAfile /path/to/ca.pem`. Do not bypass certificate verification.

```sh
	host=mcp.linear.app
	port=443
	openssl s_client -connect "$host:$port" -servername "$host" \
		-verify_hostname "$host" -verify_return_error -brief -alpn h2,http/1.1 \
		-min_protocol TLSv1.2 -max_protocol TLSv1.3 \
		-groups '*X25519MLKEM768:P-384:*X25519:P-256' </dev/null
```

The probe sends no HTTP request and uses no API key, OAuth token, AWS credentials, or client
certificate. The group list matches the AWS-LC defaults in rustls 0.23.48, which puts the hybrid
group first even without `prefer-post-quantum`. The `*` prefix sends both the hybrid and the X25519
key shares in the first ClientHello. OpenSSL is a separate TLS client, so this probe does not
establish what a running Cupel process or proxy negotiated.
For a TLS hop with a different client policy or a path the probe cannot reproduce, confirm the
version and group with that client's or the terminator's handshake telemetry. Otherwise, mark
the deployed hop as unverified.

## Record the result

For each hop, record the UTC time, source network, destination and SNI, probe or client version,
certificate verification result, TLS version, and negotiated group. Use `Protocol version` and
`Negotiated TLS1.3 group` or `Peer Temp Key` from OpenSSL. Do not infer the group from the cipher
suite.

| Result | Record |
| --- | --- |
| TLS 1.3 with `X25519MLKEM768` | Hybrid key exchange. The result does not make certificate signatures post-quantum. |
| TLS 1.2, or TLS 1.3 with a classical group such as `X25519`, `P-256`, or `P-384` | Classical fallback. Record the selected group or note if none was reported. |
| Probe fails, output is ambiguous, or the hop is not reachable | Unverified. Record why. |
| Plaintext hop | No TLS. |

If the probe falls back to classical key exchange, repeat it with `-tls1_3` in place of both
protocol bounds and `-groups X25519MLKEM768` in place of the group list. If the second
handshake succeeds, the peer supports hybrid but did not select it in the first probe. Keep the
first result as classical fallback. If the second handshake fails, record the error. Mark the
group as unsupported only if the peer's TLS policy or handshake logs confirm it. A timeout,
certificate error, or generic handshake failure leaves hybrid support unverified.

Repeat the check after changes to endpoint URLs, regions, DNS or egress, proxy or broker routing,
or the TLS stack or its configuration. After a Cupel dependency change, use
`cargo tree --locked -p cupel-tui -p cupel-acp --target "$target" -e normal,features -i rustls`
for each [release target](../.github/workflows/promotion.yml). Confirm reqwest resolves
`__rustls-aws-lc-rs` and `aws-smithy-http-client` resolves `rustls-aws-lc`. Check the locked
rustls version's AWS-LC group order before reusing the probe.
