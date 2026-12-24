# Updating tablebricks.app

The website host checks GitHub’s latest stable release every five minutes.
The user timer runs independently of the GitHub Pages update feed. A failed
check leaves the last good page in place. nginx can cache HTML for five minutes.

`site/index.html.tmpl` is a Python string template. Escape any literal `$` as
`$$`; all version and download placeholders are validated before publishing.
To preview a rendered copy, run
`python3 scripts/update_site.py site/index.html.tmpl build/index.html` with an
existing build directory. Keep the template outside the web root.

## Install or refresh on rselbach.exe.xyz

Run from the repository root. The site owner's systemd user manager has
lingering enabled. The site's CSS, JavaScript and images are deployed separately
to `/var/www/tablebricks` and must match the template.

```sh
ssh rselbach.exe.xyz 'mkdir -p ~/.local/share/tablebricks-site ~/.config/systemd/user'
scp scripts/update_site.py site/index.html.tmpl rselbach.exe.xyz:.local/share/tablebricks-site/
scp packaging/site/tablebricks-site.{service,timer} rselbach.exe.xyz:.config/systemd/user/
ssh rselbach.exe.xyz 'systemctl --user daemon-reload &&
  systemctl --user start tablebricks-site.service &&
  systemctl --user enable --now tablebricks-site.timer'
```

Check the most recent runs with
`ssh rselbach.exe.xyz 'journalctl --user -u tablebricks-site.service -n 20'`.
