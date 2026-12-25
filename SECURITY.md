# Security

HuitzilAV reads files and answers from servers that nobody has checked, so a file that crashes it, makes it use too much memory or never ends is a bug worth reporting.

Please report security problems privately: on GitHub, open the **Security** tab of this repository and choose **Report a vulnerability**. Don't open a public issue for them.

Helpful: the commit, a short description, and a file or a server's answer that shows the problem. This is a small project, so an answer can take a few days.

There are no releases yet. Fixes go to the main branch only.

What the project does about it: the parsers contain no `unsafe` code, sizes read from a file are checked against limits, and every parser has [fuzz targets](fuzz/README.md).
