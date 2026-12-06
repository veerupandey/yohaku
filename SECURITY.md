# Security policy

Report a vulnerability privately through GitHub's **Security → Report a vulnerability**. If the form is unavailable, use a private contact listed on [Rakesh Pandey's GitHub profile](https://github.com/veerupandey).

Include the version or commit, Linux distribution and architecture, a minimal reproduction, and the boundary affected. Remove provider keys, phone credentials, repository contents, and private artifacts from attachments.

The preview isolates runs on a dedicated Linux worker under one operator account. Treat the worker socket and state directory as private. See the [architecture](docs/architecture.md) for the sandbox, browser grants, and handling of uncertain actions.
