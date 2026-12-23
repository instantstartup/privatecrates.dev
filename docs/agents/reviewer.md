Private Crates is a registry other companies' builds trust, and this repository is public. Send back, beside keel's own list:

- a way for one customer to see, change or learn of another's crates, names or members;
- a permission check that is skipped, kept past its time limit, or passed when GitHub can't answer;
- a token compared with `==`, or a secret, a crate's name or an organisation's name in a log, a metric or an error;
  errors are logged as `error:% = LogChain(&e)`, each cause's Display once; an error type's Display leaves its source
  out and holds no URL, response body or file text;
- a webhook acted on before its signature is checked;
- a build of the server that needs Private Crates itself to be up;
- private information, or an unfixed security hole, in code, comments, commits or the pull request;
- `SPEC.md`, `docs/deploy.md` or a page of the website left saying what is no longer true.
