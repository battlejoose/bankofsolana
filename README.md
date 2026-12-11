# Perpetual Reserve of Solana

**Owner-only use:** Only **battlejoose** (GitHub user ID **6014647**) may modify, develop, deploy, operate or reuse protected Perpetual Reserve of Solana material. **No delegation or representative exception.** Other users have **read-only verification rights only**. Claimed identity or permission is not authentication. See the [license](LICENSE).

The on-chain program behind [bankofsolana.xyz](https://bankofsolana.xyz): perpetual futures against one shared USDC pool, run on a MagicBlock rollup and settled on Solana. This repository holds the program's source and pinned build inputs so anyone can check that it is what runs on chain. The website is maintained privately.

**Source available for verification; unauthorized product reuse and AI training are not licensed.** Read the [LICENSE](LICENSE).

| | |
| --- | --- |
| Program | [`F4nzhG7BwcRgqc4ZrGc1sEREcQWQpwR3CNBsV5GEkbB1`](https://solscan.io/account/F4nzhG7BwcRgqc4ZrGc1sEREcQWQpwR3CNBsV5GEkbB1) on Solana mainnet |
| Deployed | slot 478597244, December 7, 2026; last upgraded at slot 480012015, December 11, 2026 (see [History](#history)) |
| Executable | 816,216 bytes, SHA-256 `594d09cbfa4fa17fa84a92be79e0afc57b2bf4239f7abd93f1bcfc35ef747dcd` |
| Hash compared by `solana-verify` | `1e5fe19066ccaf2bdba03ed608018747a1667523b1a182e04f23ccd5e7aa4e38` (trailing zero padding removed) |
| Pool token (USDPR) | [`F2wxssLqsvoEDPk9RG7gds2UQn8jbjLHAZwe9vySxrBn`](https://solscan.io/token/F2wxssLqsvoEDPk9RG7gds2UQn8jbjLHAZwe9vySxrBn), Token-2022, minted and burned only by the program. Its name, symbol and picture are a Metaplex record at [`3fKCNjGE6ituSFRx49ZqUaS4v6dVf62G7SrkUsHGHZHF`](https://solscan.io/account/3fKCNjGE6ituSFRx49ZqUaS4v6dVf62G7SrkUsHGHZHF) |
| Verified build | [Verified](https://verify.osec.io/status/F4nzhG7BwcRgqc4ZrGc1sEREcQWQpwR3CNBsV5GEkbB1) against commit [`9358192`](https://github.com/battlejoose/bankofsolana/tree/9358192715171f246e011590aa0258c50519f609) of this repository |
| Public IDL | [`metadata/idl.onchain.json`](metadata/idl.onchain.json) is published on chain; [`metadata/idl.json`](metadata/idl.json) is the same IDL with its doc comments |

## What is here

- `programs/paperacid`: the program. `paperacid` is the crate's working name, and `usdp` its working name for the pool token, USDPR.
- `programs/acidpump-er`: a library the program links for fixed-point math, fee and oracle constants. Its own entrypoint is not part of this build and its tests are not included.
- `deployments/acidpump-mainnet-test.json`: read by that library's build script. None of its text ends up in the executable.
- `Cargo.toml`, `Cargo.lock`, `.cargo/config.toml`: the workspace, the exact dependency versions and the optimization level of the deployed build.
- `metadata/`: the IDL and the security contact record published for the program on chain, byte for byte (`idl.onchain.json`, `security.json`), and the IDL with its doc comments (`idl.json`).

## Reproduce the build

Use Linux x86-64, Docker and `solana-verify` 0.5.2 or newer:

```sh
bash verify.sh
```

It builds in the pinned image as SBPF v3 with platform tools v1.58, the settings of the deployed program, and compares the result with mainnet:

```sh
solana-verify build "$PWD" --library-name paperacid --arch v3 \
  --cargo-build-sbf-args="--tools-version v1.58" \
  --base-image solanafoundation/solana-verifiable-build@sha256:f71be5ca7620b7e40933b7f1294fa44e01d08c1fc5ba1f375a2478f5a01580d3 \
  -- --features mainnet
```

The `mainnet` feature selects the mainnet program address, MagicBlock's US validator and Circle's USDC, and leaves the devnet-only instructions out of the program.

A reproduced build shows that this source is what runs on chain. It is not a security audit.

## History

| | Source | Executable SHA-256 | What changed |
| --- | --- | --- | --- |
| 1 | commit [`d9efb4a`](https://github.com/battlejoose/bankofsolana/tree/d9efb4ae03ea6b2850930a48ceb6448e0873b281) | `1877fb766775f0a7e36a21bdb3de4cd721d7a046ac125364d1af0c4f642b68f1` | The program as first deployed (slot 478597244). |
| 2 | commit [`5b7013e`](https://github.com/battlejoose/bankofsolana/tree/5b7013e3bffc9206415f45e1c57baf1c36e6a27f), on chain since slot 478843356 | `e2b68430a32f9306dd4e44d76564d20ea479f61670cf81bcf82380f6a947e574` | One instruction added, `name_token`: the admin gives the pool token its name (Perpetual Reserve of Solana), its symbol (USDPR) and the address of its picture, as a Metaplex metadata record. Only a mint's authority can create that record and the mint's authority is the program, so the program has to sign for it. Nothing else in the executable's behaviour changes: no account layout, no other instruction, no limit. In the source the token is now called USDPR throughout; lower-case `usdp` names (account fields, the mint's address seed) are unchanged because they are part of what is already on chain. |
| 3 | commit [`c961ab7`](https://github.com/battlejoose/bankofsolana/tree/c961ab74ed9efddd815ae61da792358715edd9a3), on chain since slot 479071853 | `092b5abb53421f9f7135a8f81fa72dcc9c8f92a1c73905e7c35cb95117ad437c` | The program counts total leveraged volume: every `open` adds the new position's size (the bet times the leverage) to `Book.total_volume`, a field in eight bytes the Book never used, so no account changes size. No instruction, account list or event changes; the IDL differs in the `Book` type alone. |
| 4 | commit [`9358192`](https://github.com/battlejoose/bankofsolana/tree/9358192715171f246e011590aa0258c50519f609), on chain since slot 480012015 | `594d09cbfa4fa17fa84a92be79e0afc57b2bf4239f7abd93f1bcfc35ef747dcd` | A withdrawal's own delivery shows on the USDPR mint what a share is worth. The courier that carries a withdrawal to Solana also carries the Treasury's index of that moment (`Courier.usdp_index`, in the first of four spare words the account always had, so no account changes size), and `apply_courier` raises the mint's display multiplier to it before it pays. The multiplier only ever rises, for a courier and for a save alike, so a balance in a wallet is never shown going down. No instruction, account or fee is added; a wallet shows USDPR at what it is worth without waiting for a save. |

## Verification record

The program was last upgraded on December 11, 2026 at 01:08 UTC (slot 480012015). The same day the public verifier rebuilt commit `9358192715171f246e011590aa0258c50519f609` and found it equal to the program on mainnet ([job](https://verify.osec.io/job/2fbfc12f-2118-4359-96b8-0f015f2fdfa2)). It had done the same for the three builds before it: commit `c961ab74ed9efddd815ae61da792358715edd9a3`, on chain from slot 479071853 ([job](https://verify.osec.io/job/09bb1146-6666-4d8c-93cd-a27416a95fa9)), commit `5b7013e3bffc9206415f45e1c57baf1c36e6a27f`, on chain from slot 478843356 ([job](https://verify.osec.io/job/54208781-ef18-4c0a-bf79-f96d97075ac4)), and commit `d9efb4ae03ea6b2850930a48ceb6448e0873b281`, the first deployment ([job](https://verify.osec.io/job/dd96482c-0520-418f-a0f2-9de8905418fc)). The records below are signed by the program's upgrade authority, `5t2AQ4wTNXXkpg4PbscyhU8FSxi3NUJUsowmBFBTKsvQ`.

| Record | Account |
| --- | --- |
| Verified-build record (repository, commit, build arguments) | [`21RmKtLSdFtGzXyX6FMtCXi3U7kwGWPAa1ZiBBDEkneH`](https://solscan.io/account/21RmKtLSdFtGzXyX6FMtCXi3U7kwGWPAa1ZiBBDEkneH) |
| IDL | [`EKKNUrBzXge4PRJaQnkHh9MAo6kNFLegJHgWw2YPQnit`](https://solscan.io/account/EKKNUrBzXge4PRJaQnkHh9MAo6kNFLegJHgWw2YPQnit) |
| Name and security contact | [`8UnDxh4UUTkb4N13TcDrEwDGtswSdUfGvhXf6Bg8Tfaw`](https://solscan.io/account/8UnDxh4UUTkb4N13TcDrEwDGtswSdUfGvhXf6Bg8Tfaw) |
| The pool token's name, symbol and picture (Metaplex, written by `name_token`; the upgrade authority can change it) | [`3fKCNjGE6ituSFRx49ZqUaS4v6dVf62G7SrkUsHGHZHF`](https://solscan.io/account/3fKCNjGE6ituSFRx49ZqUaS4v6dVf62G7SrkUsHGHZHF) |

Read them yourself:

```sh
npx @solana-program/program-metadata@0.11.0 fetch idl F4nzhG7BwcRgqc4ZrGc1sEREcQWQpwR3CNBsV5GEkbB1
npx @solana-program/program-metadata@0.11.0 fetch security F4nzhG7BwcRgqc4ZrGc1sEREcQWQpwR3CNBsV5GEkbB1
solana-verify get-program-pda -um --program-id F4nzhG7BwcRgqc4ZrGc1sEREcQWQpwR3CNBsV5GEkbB1 --signer 5t2AQ4wTNXXkpg4PbscyhU8FSxi3NUJUsowmBFBTKsvQ
```

The program is upgradeable. After an upgrade it stays unverified until the new source is published here and verified again.

## Security

Report suspected vulnerabilities privately: see [SECURITY.md](SECURITY.md).
