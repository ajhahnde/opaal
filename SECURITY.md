# Security policy

## Reporting a vulnerability

[Report a vulnerability privately on GitHub](https://github.com/ajhahnde/opaal/security/advisories/new).
Keep details out of public issues, pull requests, and discussions.

### What to include

- The OPAAL version or commit, operating system, and CPU architecture.
- The affected component and any permissions or configuration needed.
- Minimal steps to reproduce the problem using synthetic data.
- What you expected, what happened, and the security impact.

Remove credentials, secrets, private paths, and unrelated system data from
examples, logs, screenshots, and attachments.

### Coordinated disclosure

Maintainers will acknowledge your report, assess the impact, and work with
you privately to verify the issue. Please coordinate public disclosure with
the maintainers so affected users can apply a fix or mitigation.

## Supported versions

Only the [latest stable release](https://github.com/ajhahnde/opaal/releases/latest)
is supported for security fixes. Backports to earlier releases are not
guaranteed. Check the release notes before assuming a fix on `main` has shipped.

## Security model

> [!WARNING]
> OPAAL does not sandbox external programs. Only run scripts and programs
> you trust. A program can use your operating system permissions and may
> have access to credentials in your environment.

### External programs

In standalone scripts and interactive sessions, `^program` explicitly starts
an external program in the foreground. The child receives the session's
environment. OPAAL does not audit what the child does.

### Project tasks

Declaring an action or importing a project grants no additional access to
files, processes, networks, secrets, or clocks.

Review the saved plan before running a task. For each run, `opaal task run`
requires the exact plan digest via `--accept`. Before the task can act, OPAAL
checks the source, inputs, permissions, tools, targets, and plan expiry
against the saved plan and verifies the required host enforcement.

### Embedded applications

Applications using OPAAL's operational APIs must explicitly authorize each
requested operation. HTTPS uses only the certificate authorities supplied
for the endpoint. The secret API passes secret bytes only through a single-use
`SecretHeader`.

Processes launched through these APIs receive only the explicitly configured
environment. OPAAL cannot enforce restrictions on what a child does after
launch. Granting permission to launch it requires explicit acknowledgement
of that limitation.

## What to report

Please report suspected violations of these boundaries, even without memory
corruption. The following examples illustrate what to look for.

- A command runs during task inspection.
- A task runs with a different plan or inputs than the user approved.
- An operation bypasses a required filesystem or network permission.
- A controlled process receives an environment variable that was never
  configured for it.
- A secret appears in diagnostics, logs, or task evidence.
- An official release archive appears to have been tampered with.

## Release integrity

Download the archive and its matching `.sha256` file from the same
[GitHub release](https://github.com/ajhahnde/opaal/releases). Compare the
archive's SHA-256 digest with the published checksum before extracting it.
If they differ, do not use the archive. Report the release tag, filename,
and both digests privately.

Repository checks use read-only tokens. Crate publication is disabled.
The release workflow produces archives and checksums as workflow artifacts.
The maintainer creates the tag and publishes the verified files.
