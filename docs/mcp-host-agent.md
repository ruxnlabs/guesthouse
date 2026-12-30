# Running a host agent with MCP tools only

This guide shows how to run an automated agent against Guesthouse VMs where the agent receives only `ruxn-mcp` tools and has no host shell or host filesystem tools.

## 1. Create a base VM and lock down permissions

All MCP capabilities are off by default except read-only status/listing. Opt in per VM on the base machine (or on each throwaway clone):

```sh
guesthouse-vm set <vm> allow-mcp on
guesthouse-vm set <vm> allow-mcp-exec on
# Keep allow-mcp-admin off unless elevated guest commands are required:
guesthouse-vm set <vm> allow-mcp-admin off
# Allowlist only specific host directories for file copies (read, write, or read-write):
guesthouse-vm mcp-folder <vm> add work /path/to/exchange read-write
guesthouse-vm set <vm> mcp-cp-max-mib 64
```

`duplicate`, `export`, and `import` strip MCP allow-lists and exec/admin flags by default so copies do not silently inherit access.

## 2. Disable guest outbound networking

Set the VM's network mode to `off` (alias for `none`) while the VM is stopped:

```sh
guesthouse-vm set <vm> network off
```

- On Linux QEMU guests (including Ubuntu), `network off` configures restricted user-mode networking (`restrict=on`) so the guest cannot reach the internet or the host loopback.
- On the native VMM (macOS and Linux), `network off` keeps the guest isolated with no outbound internet.
- Guest `exec` and `cp` continue to work over the dedicated virtio-serial `agent.sock` v2 channel even with outbound networking disabled.

## 3. Use throwaway clones and parallel slots

Prefer ephemeral copy-on-write clones so each agent run starts clean and leaves the base VM untouched:

```sh
guesthouse-vm duplicate <base-vm> --name run-1 --throwaway --delete-when-stopped
```

- On Linux, Guesthouse supports up to **16** concurrent VM slots (`SLOTS = 16`, `GUESTHOUSE_SLOT=0..15`).
- On btrfs, clone probes and disk copies match the source file's `+C` (`FS_NOCOW_FL`) attribute on empty destination files before issuing `FICLONE`, so reflinks succeed even when the source and destination folders differ in NOCOW defaults.

## 4. Configure `ruxn-mcp` over stdio

Run your agent harness with host shell/filesystem tools disabled and only the `ruxn-mcp` server enabled:

```json
{
  "mcpServers": {
    "guesthouse": {
      "command": "ruxn-mcp",
      "args": ["--transport", "stdio"]
    }
  }
}
```

Through this configuration, the agent can list VMs, create throwaway clones, manage snapshots, inspect screenshots/UI input, run `exec`, and copy single files or recursive directory trees (`"recursive": true` over `agent.sock` v2) strictly through the allowlisted `mcp-folder` entries (with `read`/`write`, `--hidden`, symlink, overwrite, byte, and 10,000-entry limits enforced across the whole tree).
