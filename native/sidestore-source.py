#!/usr/bin/env python3
"""Write the SideStore/AltStore source (source.json) for the newest build.
usage: sidestore-source.py OWNER/REPO TAG VERSION BUILD SIZE NOTES"""
import json, sys
from datetime import datetime, timezone

repo, tag, version, build, size, notes = sys.argv[1:7]
base = f"https://github.com/{repo}"
raw = f"https://raw.githubusercontent.com/{repo}/main"
print(json.dumps({
    "name": "Focus",
    "identifier": "io.github.tombert.focus.source",
    "sourceURL": f"{base}/releases/download/sidestore-source/source.json",
    "website": base,
    "apps": [{
        "name": "Focus",
        "bundleIdentifier": "io.github.tombert.focus",
        "developerName": repo.split("/")[0],
        "subtitle": "OmniFocus-compatible tasks, synced over WebDAV",
        "localizedDescription": "Focus: actions, projects, tags, perspectives, review and forecasts, "
                                "syncing with OmniFocus through your own WebDAV server.",
        "iconURL": f"{raw}/native/ios/App/App/Assets.xcassets/AppIcon.appiconset/AppIcon-512@2x.png",
        "tintColor": "#95E454",
        "category": "productivity",
        "versions": [{
            "version": version,
            "buildVersion": build,
            "date": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
            "localizedDescription": notes,
            "downloadURL": f"{base}/releases/download/{tag}/Focus.ipa",
            "size": int(size),
            "minOSVersion": "16.0",
        }],
        "appPermissions": {"entitlements": [], "privacy": {}},
    }],
    "news": [],
}, indent=2))
