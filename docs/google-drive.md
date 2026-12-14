# Backing up to Google Drive

Dailies can copy your original footage and your library to Google Drive. It uses **your own** Google sign-in app (an "OAuth client"), so your files go straight from your computer to your Drive. Nobody else is involved, and Dailies can only see the files it made.

You set this up once. It takes about 10 minutes.

## 1. Make your own Google OAuth client

1. Go to <https://console.cloud.google.com/> and create a project. Call it "Dailies".
2. Open **APIs & Services → Library**, search for **Google Drive API** and click **Enable**.
3. Open **APIs & Services → OAuth consent screen** (also called *Google Auth Platform*):
   - User type: **External**.
   - App name: "Dailies". Use your own email address for the support and developer contacts.
   - Under **Data access**, add this scope: `https://www.googleapis.com/auth/drive.file`
     (Dailies can only see files it created. Google doesn't need to review this scope.)
4. Under **Audience**, click **Publish app** so it says **In production**.
   Don't leave it in "Testing". In testing mode Google signs you out after 7 days and backups stop.
5. Open **Clients → Create client**. Pick type **Desktop app** and name it "Dailies".
6. Copy the **client ID** (it ends in `.apps.googleusercontent.com`) and the **client secret**. Keep both in your password manager.

**Keep that pair safe.** You need the same client ID and secret to restore on a new computer. A different client can't see backups made with this one.

If you use a Google Workspace account, your admin may have to allow the client (*Security → API controls → App access control*).

## 2. Connect Dailies

1. In Dailies, open **Status → Backup → Connect Google Drive**.
2. Paste the client ID and client secret, then click **Connect Google Drive**.
3. Your browser opens Google's sign-in page. Pick your account and allow access to "files created by this app".
4. The browser says "Success" and Dailies shows that Google Drive is connected.

Backups start by themselves after each import. You can also click **Back up now**.

## Where things go

Everything is in `My Drive/Dailies/`:

- `originals/YEAR/YEAR-MONTH-DAY/`: your original camera files
- the library backup: the database, settings and colour LUTs, so you can rebuild your library on a new computer

## Backing up to a disk instead

Don't want to use Google? Use **Or back up to a folder** in the same panel and choose an external disk or a NAS share. No account is needed.

## Your client secret

Dailies keeps the client ID, secret and sign-in token in rclone's config file (`rclone/rclone.conf` in your Dailies settings folder), on your computer only. Dailies removes them from its logs. Treat that file like a password.
