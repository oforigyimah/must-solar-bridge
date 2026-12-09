import argparse
import json
import logging
import math
import signal
import sys
import threading

import serial
from serial.tools import list_ports

from .modbus import ProtocolError, Reader
from .passive import AutoReader, PassiveReader
from .service import LiveState, collect, make_server
from .telemetry import check_identity, identify, poll


def positive_float(value):
    value = float(value)
    if not math.isfinite(value) or value <= 0:
        raise argparse.ArgumentTypeError("must be a finite positive number")
    return value


def parser():
    root = argparse.ArgumentParser(description="MUST PV1800/PH1800 read-only Linux backend")
    commands = root.add_subparsers(dest="command", required=True)
    commands.add_parser("ports", help="List serial adapters")
    for name in ("identify", "read", "serve"):
        command = commands.add_parser(name)
        command.add_argument("--port", required=True, help="USB serial path, preferably /dev/serial/by-id/...")
        command.add_argument("--baud", type=int, default=19200)
        command.add_argument("--slave", type=int, default=4)
        command.add_argument("--timeout", type=positive_float, default=2.0)
        command.add_argument("--mode", choices=("auto", "listen", "poll"), default="auto",
                             help="auto listens for existing Modbus requests before choosing a mode")
        command.add_argument("--listen-timeout", type=positive_float, default=20.0,
                             help="maximum wait for a fresh observed block in listen mode")
        if name == "serve":
            command.add_argument("--interval", type=positive_float, default=5.0)
            command.add_argument("--host", default="127.0.0.1")
            command.add_argument("--http-port", type=int, default=8080)
    return root


def main():
    arg_parser = parser()
    args = arg_parser.parse_args()
    logging.basicConfig(level=logging.INFO, format="%(levelname)s %(message)s")
    if args.command == "ports":
        print(json.dumps([
            {"port": p.device, "description": p.description, "hardware_id": p.hwid}
            for p in list_ports.comports()
        ], indent=2))
        return
    try:
        connection_args = (args.port, args.baud, args.slave, args.timeout)
        if args.mode == "poll":
            reader = Reader(*connection_args)
        elif args.mode == "listen":
            reader = PassiveReader(*connection_args, cycle_timeout=args.listen_timeout)
        else:
            reader = AutoReader(*connection_args, cycle_timeout=args.listen_timeout)
    except ValueError as exc:
        arg_parser.error(str(exc))
    try:
        if args.command in ("identify", "read"):
            identity = identify(reader)
            if args.command == "identify":
                output = identity
            else:
                check_identity(identity)
                output = poll(reader, identity)
            print(json.dumps(output, indent=2, allow_nan=False))
        else:
            stale_after = max(args.interval * 3, args.timeout * 3 + args.interval)
            if args.mode != "poll":
                stale_after = max(stale_after, args.listen_timeout + args.interval)
            state = LiveState(stale_after)
            stop = threading.Event()
            server = make_server(args.host, args.http_port, state)

            def shutdown(signum, current_frame):
                raise KeyboardInterrupt

            signal.signal(signal.SIGTERM, shutdown)
            worker = threading.Thread(
                target=collect, args=(reader, state, stop, args.interval), daemon=True,
            )
            worker.start()
            logging.info("Live API: http://%s:%s/api/live", *server.server_address)
            try:
                server.serve_forever(poll_interval=0.2)
            finally:
                stop.set()
                reader.cancel()
                server.server_close()
                worker.join(timeout=args.timeout * 2 + 2)
    except KeyboardInterrupt:
        pass
    except (ProtocolError, serial.SerialException, OSError) as exc:
        logging.error("%s", exc)
        sys.exit(1)
    finally:
        reader.close()
