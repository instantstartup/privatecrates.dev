Private Crates is a registry other companies' builds trust. `SPEC.md` is its design; settle a change to it there, in the same ticket.

- **This repository is public, and a brief is published with its pull request.** A brief never describes an unfixed security hole or names a customer.
- **`dev` is the main branch here.** Railway deploys it once GitHub's CI passes. `main` is production, and only the founder moves it.
- A change to a GitHub App's permissions, a price, the terms or a promise on the website is the founder's choice.
- A brief names which of the three builds it touches: the root workspace, `crates/privatecrates-server`, or `website/` and `status/`.
