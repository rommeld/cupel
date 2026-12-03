# Start the MCP broker at boot

Use a trusted Linux host with systemd. The broker does not need the protected Cupel TUI or a terminal. The agent machine can run macOS or Linux.

1. Create a dedicated system user and group named `cupel-broker`. Create `/var/lib/cupel-mcp-broker` with mode `0700` and give that user ownership. Do not let the agent log in as this user.
2. From the extracted Linux archive, install `cupel` to `/usr/local/bin/cupel` as a root-owned executable. Install `cupel-mcp-broker@.service` to `/etc/systemd/system/`.
3. Register the upstream MCP endpoint as `cupel-broker` with `CUPEL_HOME=/var/lib/cupel-mcp-broker`. Sign in to the upstream server once. See [Run a separate broker](../../docs/mcp-run.md#run-a-separate-broker).
4. Create `/etc/cupel/mcp-broker.json` with the [write policy](../../docs/mcp-run.md#limit-unattended-writes). Give root ownership and give the `cupel-broker` group read access, not write access. For an upstream token supplied by an environment variable, use a root-owned systemd drop-in to load a private `EnvironmentFile`. Do not put the token in the service unit or the agent's environment.
5. Enable and start the service. Replace `linear` with the upstream registration ID.

	```sh
	sudo systemctl daemon-reload
	sudo systemctl enable --now cupel-mcp-broker@linear.service
	```

The service listens on `127.0.0.1:9784`. Restrict access before forwarding `/mcp` through a private HTTPS reverse proxy. The unit runs one upstream registration on this port. No terminal approval is needed for policy-authorized calls.
