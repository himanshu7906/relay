# Security and privacy

Report suspected vulnerabilities privately via [GitHub security advisories](https://github.com/himanshu7906/relay/security/advisories/new). Include the affected version and reproduction steps, without production credentials or private project contents.

Relay uses a loopback workspace API with a per-workspace authentication key. Project history and skills are stored locally under `.relay/`; global memory and account profiles are under the Windows local application data directory. Local data is not encrypted by Relay. Provider prompts include the user task and bounded excerpts of relevant stored context. Cloud agents receive the submitted context through their installed CLI. Review imported skills and provider permissions before enabling them.

Keep `.relay/`, account profile folders, API keys and private workspaces out of public repositories. Model output and stored history are treated as evidence. Provider CLI permissions and sandbox behavior govern agent-side access.
