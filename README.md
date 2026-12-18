# nx2-virtual-pad

Use a Switch 2 Pro Controller or Joy-Con 2 on Windows as a virtual controller.

The Pro Controller works over Bluetooth or USB. Joy-Cons work over Bluetooth.

## Output modes

| Mode | Appears as | Needs |
| --- | --- | --- |
| Native | Switch 2 Pro Controller (wired) | [usbip-win2](https://github.com/vadimgrn/usbip-win2) |
| Xbox | Xbox One controller | [WinUHid](https://github.com/lurebat/WinUHid) |
| DualShock 4 | DualShock 4, with motion | WinUHid |
| DualSense | DualSense, with motion | WinUHid |

Native mode is for Steam and SDL3 games, which support the controller directly.

Games' rumble reaches the controller in every mode. In a browser only DualShock 4 mode
rumbles, as Chrome and Edge can't rumble a DualSense on Windows.

## Use

```powershell
cargo run --release
```

Hold **SYNC** on the controller to pair it. Don't pair it in Windows Bluetooth settings.
After the first time, press any button to reconnect.

You can also plug the Pro Controller in with a USB cable.

If [HidHide](https://github.com/nefarius/HidHide) is installed, the app hides the real wired
controller so games only see the virtual one.

### Joy-Con 2

One Joy-Con works on its own, held sideways. Connect both to use them as one controller.

## Sources

- [SDL](https://github.com/libsdl-org/SDL) (zlib): product IDs, USB setup, calibration, motion.
- [ndeadly/switch2_controller_research](https://github.com/ndeadly/switch2_controller_research):
  Bluetooth protocol and input reports.
- [HidHide](https://github.com/nefarius/HidHide) (MIT): driver interface.

## License

MIT or Apache-2.0, at your option. `vendor/winuhid` is MIT.
