# Device permissions

waykvmviewer does not manage permissions; access is controlled by your
distribution's udev rules, session manager, groups/ACLs, and sandbox policy.

The video capture device is usually accessible by default, but HID and serial
devices require udev rules.

Install the provided rules for metadata, HID, and scaler devices on the host.
From a source checkout:

```sh
sudo cp data/udev/51-waykvmviewer.rules /etc/udev/rules.d/
```

For a Flatpak installation, download
[51-waykvmviewer.rules from GitHub](https://raw.githubusercontent.com/dionorgua/waykvmviewer/main/data/udev/51-waykvmviewer.rules)
and save it as `51-waykvmviewer.rules`. In the directory containing the downloaded
file, run:

```sh
sudo install -m 644 51-waykvmviewer.rules /etc/udev/rules.d/51-waykvmviewer.rules
```

After either method, reload the rules and reconnect the devices:

```sh
sudo udevadm control --reload-rules
sudo udevadm trigger
```

If the capture device cannot be opened:

```sh
sudo usermod -aG video "$USER"
```

## Troubleshooting

### Video

If waykvmviewer reports a permissions issue for video capture, try opening the
same device with `mpv` or another video player (replace `/dev/videoX` with the
capture dongle's device node; use `waykvmviewer --list` if unsure):

```sh
mpv /dev/videoX
```

### Check current access

```sh
ls -l /dev/video* /dev/hidraw* /dev/ttyUSB* /dev/ttyACM*
getfacl /dev/video0
id
```

A `+` in `ls -l` means an ACL is present. Use the group shown on the device
node rather than assuming it is `video`. If group-based access is configured
and no suitable ACL applies, adding your user to that group and logging in
again is one common option.

Avoid broad permission changes such as `chmod 666`, although trying it once on
a single-user machine may be acceptable while troubleshooting.

## Notes

[51-waykvmviewer.rules](../data/udev/51-waykvmviewer.rules) adds `TAG+="uaccess"` for
supported metadata, HID, and scaler endpoints. It does not add users to groups
and contains no video capture rules.
