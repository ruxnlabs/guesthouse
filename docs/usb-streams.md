# Stream USB inputs from Linux

This is a review build. It needs the Linux app, the relay under `usb-streams/` beside the app and QEMU built with the three models in `qemu/usb-streams/`. It uses Python 3, Linux evdev, PipeWire and GStreamer with PyGObject, GstApp, PipeWire, JPEG, audio conversion and video scaling elements. A controller alone needs neither PipeWire nor GStreamer. The usual user permissions for the selected input still apply.

## Choose inputs

1. Start the VM with the matching QEMU build. In **Hardware → USB Devices**, open **Read only** on an unattached device.
2. Choose **Add** beside **Camera**, **Microphone** or **Gamepad**. Repeat for another device if needed. A webcam does not automatically contribute its microphone.
3. Review the local group. For example, use video from a webcam and sound from a headset. **Stream to VM** appears for a supported group on a running VM. Remove unrelated roles to stream. **Share info** only sends the selected metadata to an approved plugin.
4. Click **Stream to VM**. Select the virtual camera or microphone in the guest application. The relay starts media capture when the guest opens its endpoint. The gamepad starts sending state when streaming begins.
5. Use **Stop stream** before switching to physical **Attach**. Selecting another VM or closing the window also ends the session. If one source disappears, reselect the group after reconnecting it.

## How the relay selects sources

The host verifies the USB enumeration and the QEMU process before inserting devices. It checks that the physical device has not already been handed to this VM. Plugging a device into the same port does not authorize a replacement. The relay looks up the exact PipeWire source using the physical USB parent, checks the endpoint and object serial during the session, and disables default routing. A missing or ambiguous source stops the operation. Configure a unique input on Linux before trying again.

| Selected input | Guest endpoint | Limits |
| --- | --- | --- |
| Camera | UVC, MJPEG at 1280 × 720, nominally 30 fps | Direct JPEG first, then conversion from raw or other JPEG modes. No exposure changes or generated frames. Actual cadence depends on the source. |
| Microphone | USB Audio Class 1, mono PCM at 48 kHz, signed 16-bit | Conversion and resampling happen on Linux. No playback or output control. |
| Gamepad | XUSB-compatible input and a separate vendor-defined HID collection | Standard controls are mapped to the common layout. Extra controls need a compatible reader. No output reports are forwarded. |

## Generic gamepad behavior

The input source is a dedicated evdev node with gamepad or joystick buttons and absolute axes. The app does not grab the device. The relay checks its character device identity, reads complete state and sends a neutral report on stop. The virtual USB identity is fixed by the guest compatibility model. It does not identify or filter the physical controller.

A single matching plugin may suggest face button and axis order through the [USB profile API](plugins.md#read-only-usb-groups). If multiple profiles match or required controls are missing, use the capability-based layout. A plugin never receives the live reports through this API. A model-specific correction belongs in the profile. Avoid a vendor switch in the host.

The extended HID endpoint uses a vendor-defined usage so the main game input does not appear twice. Each 352-byte report has a 96-byte button bitmap indexed by Linux input code, least significant bit first, followed by 64 signed little-endian 32-bit absolute axis readings. Unavailable entries are zero. Only gamepad button ranges are forwarded. This report preserves additional axes, hats, paddles and joystick buttons for aware applications. It does not carry keyboard, pointer, separate sensor interfaces, raw USB traffic, battery readings or force feedback.

## Verify the route

- In the guest, select the virtual camera and verify the subject changes while a different camera stays idle. Close preview and confirm Linux releases the capture stream.
- Select the virtual microphone. Check the meter while speaking only into the selected source. Close the recorder before unplugging it.
- In Windows, run `joy.cpl` and test the sticks, triggers, D-pad and buttons. Check extra controls with a reader for the HID format above. The standard controller panel cannot validate that format.
- Stop during a held direction. Check that input returns to neutral, then remove and reconnect a source. Nothing should resume without another selection.
- If starting fails, verify user permissions, the active PipeWire profile and that the running QEMU includes the new device models. Do not change global access permissions or substitute the default input.

## Repeatable checks

Run the Python tests from the repository root.

```sh
python3 -B -m unittest discover -s linux/app/usb-streams/tests -v
```

Set `USB_TEST_QEMU` to an absolute path to the test QEMU executable and `USB_TEST_BIOS` to its BIOS folder to include the two-cycle QMP test. That test uses the qtest accelerator, no disk and no network. The GStreamer test uses generated media. Neither test opens a physical camera or microphone.

The [Linux gamepad specification](https://docs.kernel.org/input/gamepad.html) explains physical button positions and axis conventions.
