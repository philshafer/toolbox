Running Angel on the house server
=================================

Angel runs as its own user, from a directory holding ``data/`` (the
site list, site settings, trackers, and the CA it makes in
``data/ca``) and ``static/`` (files served at their own paths, such
as ``/favicon.ico``).  Both service files listen on every address, port 8080
(HTTP: ``/ca.pem``, ``/proxy.pac``, proxy traffic) and 8443 (HTTPS:
Angel's pages).  Edit ``ExecStart`` / ``ProgramArguments`` to change
options; ``angel --help`` lists them.

Build: ``cargo build --release`` and copy ``target/release/angel`` to
``/usr/local/bin/angel``.

Linux (systemd)
---------------

::

    useradd --system --home-dir /var/lib/angel --shell /usr/sbin/nologin angel
    mkdir -p /var/lib/angel && cp -R data static /var/lib/angel/
    chown -R angel:angel /var/lib/angel
    cp service/angel.service /etc/systemd/system/
    systemctl daemon-reload && systemctl enable --now angel
    journalctl -u angel        # startup lines, errors

macOS (launchd)
---------------

Make a ``_angel`` user (System Settings > Users & Groups, or
``dscl``), then::

    mkdir -p /usr/local/var/angel && cp -R data static /usr/local/var/angel/
    chown -R _angel /usr/local/var/angel
    cp service/angel.plist /Library/LaunchDaemons/local.angel.plist
    launchctl bootstrap system /Library/LaunchDaemons/local.angel.plist
    tail /usr/local/var/angel/angel.err

To stop: ``launchctl bootout system/local.angel``.

Devices
-------

On each device open ``http://SERVER:8080/``: it links the CA
certificate to install, with steps for each kind of device, and then
Angel's HTTPS address.  For proxy mode, also set the device's
automatic proxy URL to ``http://SERVER:8080/proxy.pac``.

The front page (``https://SERVER:8443/``) has the bookmarklet: drag
it to the bookmarks bar on a desktop; on a phone, bookmark any page
and paste the bookmarklet's text over its address.

Angel's certificate is made for the address a device uses, or, for a
name, only the machine's own name (``hostname``, ``NAME.local``),
``localhost``, and any ``--tls-name NAME``: add a ``--tls-name`` for
each DNS name devices use for the server.  With a real certificate
use ``--tls-cert`` and ``--tls-key`` (and ``--tls-name`` with its name
for proxy mode's links).
