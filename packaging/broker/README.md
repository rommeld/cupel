# Start the MCP broker at boot

Use a trusted Linux host with systemd. The broker does not need the protected Cupel TUI or a terminal. The agent machine can run macOS or Linux.

1. Create a dedicated system user and group named `cupel-broker`. Create `/var/lib/cupel-mcp-broker` with mode `0700` and give that user ownership. Do not let the agent log in as this user.
2. From the extracted Linux archive, install `cupel` to `/usr/local/bin/cupel` as a root-owned executable. Install `cupel-mcp-broker@.service` to `/etc/systemd/system/`.
3. Register the upstream MCP endpoint as `cupel-broker` with `CUPEL_HOME=/var/lib/cupel-mcp-broker`. For Linear, run `cupel mcp add linear --url https://mcp.linear.app/mcp`, then choose **Sign in** for `linear` in `/plugin`. Set `allow_read` on the upstream registration to expose specific verified reads. Leave the list empty to expose none.
4. Create `/etc/cupel/mcp-broker.json` with a [write policy](#limit-unattended-writes). Give root ownership and give the `cupel-broker` group read access, not write access. For an upstream token supplied by an environment variable, use a root-owned systemd drop-in to load a private `EnvironmentFile`. Do not put the token in the service unit or the agent's environment.
5. Enable and start the service. Replace `linear` with the upstream registration ID.

	```sh
	sudo systemctl daemon-reload
	sudo systemctl enable --now cupel-mcp-broker@linear.service
	```

6. Forward `/mcp` from a private HTTPS reverse proxy to `127.0.0.1:9784`. Restrict access to both endpoints. Anyone who can reach the broker can execute policy-authorized operations without confirmation. Do not expose it to the public internet. Configure the proxy to wait at least 40 seconds and never retry POST requests.
7. On the agent host, run `cupel mcp add linear --broker --url https://broker.example.net/mcp` with your proxy's HTTPS URL. Enable the registration in `/plugin`. Do not sign in or copy upstream credentials to the agent host.

## Limit unattended writes

Set `allow_write` to an object whose keys are exact upstream tool names. Each value is a JSON Schema for the allowed arguments. Use `"type": "object"` and `"additionalProperties": false` in each schema. Set `{"allow_write": {}}` to allow no writes.

Only the broker administrator should be able to edit the policy. Restart the broker after a change to the policy, registration, or tool catalog. If the connection drops after a write, check the upstream server before trying again. The broker does not replay writes.
