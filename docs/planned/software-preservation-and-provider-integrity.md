# Software Preservation, Reverse Engineering and Provider Integrity

Status: Planned — next feature set; not implemented.

## Mission

Commercial abandonment should not mean digital extinction. Code-mod intends to support legitimate reverse engineering, preservation, recovery, repair, interoperability, improvement and continued enjoyment of games and other software, including applications long lost to time, abandoned binaries, missing source code, obsolete formats and discontinued infrastructure. Preserve functional software, not merely historical artifacts, and enable community maintenance and evolution where lawful.

## Planned comprehensive reverse-engineering toolset

Integrate binary inspection, disassembly and decompilation, debugging, symbol and format analysis, compatibility investigation, recovery and regression verification through auditable tool interfaces. Evaluate existing tools before selecting dependencies. Preserve original artifacts and distinguish reconstructed behavior from recovered source. Support authorized game modding, accessibility, performance improvements and legacy compatibility.

## False-positive mitigation

Evaluate technical operations by context, authorization, purpose and effects rather than keywords or tool names alone. Distinguish legitimate debugging, hooking, binary analysis and modding from harmful activity. Provide clear explanations for denials; never silently replace requested functionality with stubs or conceal failures. Measure false positives and false negatives on representative fixtures, preserve genuine security protections, and independently verify changes regardless of model provider.

## Anthropic boycott and provider exclusion

As a voluntary project policy supporting research freedom and development integrity, code-mod plans to exclude Anthropic and Claude services. The operator's concerns about restrictions and possible interference motivate a precautionary boycott; allegations of intentional production sabotage are not established facts. This is not an attempt to suppress competition or dictate other developers' choices.

Enforce the policy in code, not merely prompts. Deny detected Anthropic models, endpoints, SDK runtime integrations, Claude Code invocations, agent delegation, third-party gateways, automatic selection and fallback, remote execution, and Anthropic-dependent plugins or MCP services. Deny unverified AI provider routing by default. Provider-neutral protocols and independent implementations are not prohibited solely by historical origin. Do not block inert documentation or ordinary analysis merely because it mentions Anthropic.

## Implementation sequence and acceptance criteria

- Inventory provider selection, agent dispatch, MCP/plugin registration, managed shell execution, network mediation and fallback paths in the active Rust workspace.
- Establish a centralized, fail-closed provider policy and enforce it at each relevant execution boundary before dispatch, including redirects and fallback. Verify provider identity using trusted configuration and available provenance evidence, not self-reported names alone.
- Add explicit denial reasons and redacted audit records; never log credentials. Preserve unrelated functionality and avoid destructive dependency removal.
- Test direct and indirect Anthropic routes, aliases, unknown providers, fallback, managed execution, independent local models, neutral tooling and benign mentions. Confirm blocked operations are not dispatched.
- Build representative authorized preservation and reverse-engineering fixtures; measure false-positive and false-negative rates and verify working code is not silently altered.
- Document coverage gaps, especially opaque remote services and execution outside managed boundaries. No provider exclusion can guarantee absence of sabotage or undisclosed routing.
- Run the repository's required build and regression validation before promoting runtime changes.

This document records planned work only. No runtime enforcement or tool integration is claimed by its addition.
