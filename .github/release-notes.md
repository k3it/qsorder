<!-- What is new: write it here, then delete this line and publish the release. -->

**Which file?** The desktop app (recommended) comes as an installer: `-setup.exe` or `.msi` for Windows, `.dmg` for macOS (Apple Silicon), `.deb` or `.AppImage` for Linux. The `.zip` files hold the console program.

**Windows: the downloads are not code-signed yet.** When you start the installer, Windows may show "Windows protected your PC". Click **More info**, then **Run anyway**. To confirm the file is the one published here, compare `Get-FileHash <file>` in PowerShell with SHA256SUMS.txt.

Please report problems at https://github.com/k3it/qsorder/issues.
