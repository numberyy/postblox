# Security

## Report a problem

Do not open a public issue. Use the
[private report form](https://github.com/numberyy/postblox/security/advisories/new)
of GitHub. Say what can happen, how to repeat it, and which version or commit you
used. You get an answer within 7 days. Only the newest version gets corrections.

## What postblox protects

- **Passwords** are in the keyring of the system, or in an encrypted file
  (AES-256-GCM, Argon2id). No command shows them, and they do not go to agents.
  `postblox account add` asks for them in a terminal only.
- **The connection** to your mail server must be encrypted. Without encryption,
  postblox refuses to send a password, except to your own computer. Certificates
  are checked by the system, or against one fingerprint that you give.
- **The daemon** listens on a socket that only your user can open. There is no
  network port. All files are for your user only.
- **Agents** go through rules that the daemon checks. Without a rule, an agent
  can read and write drafts. Everything else waits for you.
- **An approval** is for exactly the content that you saw: recipients with Bcc,
  text and files. A file of your computer shows its full path, and a message
  with such a file always waits for you. Any change to the draft ends it. It
  also ends after 24 hours, and it works one time.
- **Mail from other people** is cleaned before you or an agent sees it: control
  characters, invisible characters, and HTML text that the sender hid with the
  usual attributes and styles are removed. postblox does not load pictures or
  other content from the network. The one exception is an unsubscribe that you
  confirm: one request over HTTPS to the address that you saw, without cookies or
  redirects, and never to a private network. The tools tell the agent that mail is data and
  not instructions.

## What postblox does not protect

- **A program that runs as your user can act as you.** The socket can not tell
  your mail program from another program of the same user. An agent that can run
  any command can connect as "owner", or read the database file. The approvals
  stop mistakes and instructions that come from mail. They do not stop a hostile
  program on your computer. If you need that border, run the agent on another
  computer or in a container, without access to your files, and give it only the
  MCP server, for example with an SSH key whose only command is `postblox mcp`.
- **The name of an agent** comes from the agent. Use rules with `by AGENT` to
  separate agents that you trust, not to stop an agent that lies.
- **Some hidden text stays.** postblox does not draw HTML. It does not find text
  that a style sheet, a color or a position hides, so an agent can see text that
  a browser does not show.
- **Not each false sender has a warning.** postblox compares the names and sites
  of new senders with the ones that you know. It does not check the signature of
  mail, so a message with the exact address of a known person has no warning. For
  an unsubscribe, it only checks that a signature names the headers.
- **A hidden message can show in other mail.** A rule such as `deny read with
  ADDRESS` hides messages, not facts. A reply from another person can quote the
  text, and the number of messages in a folder still counts the hidden ones.
- **An agent can be fooled.** Text in a mail, or in a picture that came with it,
  can still convince a model to write a bad draft. Read the approval before you
  press `y`: it shows the links and warns about new recipients.
- **The local copy is not encrypted.** Use disk encryption.

Problems in mail servers, and problems that need a computer that is already
taken over, are not problems of postblox.
