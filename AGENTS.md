# Connecting an agent to trjb

`trjb` is a TRUEOS machine. It has two SSH entry points:

- Port 22 is the human shell. It opens the normal Shell3 TUI with its prompt, Tab modes, and
  terminal rendering. `SessionExec` is rejected here.
- Port 2222 is the AI shell. It is a plain-text command channel: `SessionShell` is rejected and
  `SessionExec` is parsed with `arf` in `src/shell3/ssh_ai.rs`. The AI never sees the Shell3
  prompt, Tab modes, or terminal control sequences.

The AI leg answers commands such as:

```text
ssh -p 2222 trjb "log tail 40"
ssh -p 2222 trjb "log grep trauma 80"
ssh -p 2222 trjb "log profile list"
ssh -p 2222 trjb "log profile \"Blueprint / HV\""
ssh -p 2222 trjb "log set blueprint trace"
ssh -p 2222 trjb "help"
```

Do not add `ai` as a command prefix, a control character, or another handshake. Do not make the
AI use the port-22 prompt. Do not mix the two legs. If new commands are needed, add them through
the `arf` parser in `src/shell3/ssh_ai.rs` and call the existing read-only Shell3 services.

Connecting from a host automation script over port 22 still requires a real PTY size, such as
120x40. Port 2222 does not need a PTY because it is exec only.
