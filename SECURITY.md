# Security

## Reporting a problem

If you find a security problem in Dailies, please report it privately:
open the **Security** tab of this repository and click **Report a vulnerability**.
Please don't open a public issue for it.

You'll get a reply as soon as possible. Once a fix is out, the report can be made public.

## How Dailies is built to stay safe

- Everything runs on your own computer. Your clips, faces, voices and transcripts are never
  sent anywhere unless you turn on Google Drive backup.
- The app's local web server only listens on `127.0.0.1`, so other computers can't reach it.
- Google Drive backup only asks for access to the files Dailies itself creates.
- Downloaded helper programs and AI models are checked against a known SHA-256 hash.
