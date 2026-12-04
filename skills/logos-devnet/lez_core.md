# lez_core through logosctl

What `lez_core` 0.8.0, the LEZ module in a `logosctl` session, expects. A session's env (`source <(logos-devnet session env <name>)`) points `logosctl` at its daemon, where the wallet is open.

- Account ids are hex. `get_public_account_initial_key str:<hex>` gives a wallet account's initial key as 64 hex: `logos-devnet fund --key` takes it with `00` in front, for an account never used. A session's `LOGOS_DEVNET_ACCOUNT_HEX` is its account in that form, a group's `accounts.json` has each account's `hex`, and `logos-devnet account <id>` prints any id in both forms.
- Amounts are 16 little-endian bytes in hex: 1000 lepta is `e8030000000000000000000000000000`.
- Strings take a `str:` prefix. Booleans go bare, as `true` or `false`.
- `get_balance str:<hex> true` reads a public account and `... false` a private one, in lepta. An empty result means the call failed.
- A transfer returns a JSON string with `success`, `error`, `tx_hash` and the `fee` it paid: `| jq -r .result | jq -r .tx_hash`. `logos-devnet tx --wait <hash>` returns once a block holds it, instead of a `sleep`.
- A private balance needs the wallet synced first: `call lez_core sync_to_block <block>`, with the block from `logos-devnet tx --wait --json <hash> | jq .block`.
- `transfer_public str:<from> str:<to> str:<amount> str: false` pays a public account. The last two arguments are the fee settings, `str:` for the wallet's own or a JSON object with `gas_limit`, `max_fee`, `tip` or `allow_revert`, and `dry_run`, `true` to only price it. Every transfer pays a fee, a few thousand lepta for a public one. `transfer_shielded_owned` with the same arguments shields funds into one of the wallet's own private accounts, which `create_account_private` makes. In dev mode its proof takes about a second.

https://github.com/drptbl/logos-devnet/tree/main/examples/sessions runs these end to end.
