# dj-balloon-printer

Polls DomJudge for pending balloons, prints a receipt for each on an ESC/POS thermal printer, and marks the balloon done once it printed.

## Printer setup

The printer is talked to over serial at 9600 8N1 and expected at `/dev/thermal-printer`. Our printer hangs off a Prolific USB-serial adapter (`067b:23a3`), so a udev rule creates the symlink and puts the port in raw mode:

```
SUBSYSTEM=="tty", ATTRS{idVendor}=="067b", ATTRS{idProduct}=="23a3", \
  SYMLINK+="thermal-printer", GROUP="nwerc", MODE="0660", \
  RUN+="/bin/stty -F /dev/%k raw -echo -echoe -echok 9600"
```

Swap in your adapter's IDs (`lsusb`) and a group your user is in, then `udevadm control --reload && udevadm trigger`. Receipts are PC850-encoded; if umlauts or the map come out wrong, check which code pages your printer has:

```
cargo run --bin print-charset > /dev/thermal-printer
cargo run --bin print-map-test > /dev/thermal-printer
cargo run --bin probe-status       # paper/cover status over the serial link
```

## Running

Edit `config.toml` (DomJudge URL, contest id, credentials, problem colors), then run from the directory that holds it:

```
cargo run --release
```

Keys: `p` pause, `r` resume, `d` mark the current balloon done without printing, `?` help, `q` quit. Progress is journaled to `state.jsonl`. After a crash, any balloon that was fetched but not yet acked gets printed again.

To test without a real contest, start the mock server and set `url = "http://127.0.0.1:8080/"` under `[domjudge]`:

```
cargo run --bin mock-dj -- scenarios.json
```
