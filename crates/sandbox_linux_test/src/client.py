import asyncio, errno, ipaddress, os, random, select, socket, struct, sys

FAKE = ipaddress.ip_network("198.18.0.0/15")
FAKE_V6 = ipaddress.ip_network("fd73:6564:646e:7300::/64")

def echo(stream):
    stream.sendall(b"ping")
    try:
        return stream.recv(4) == b"ping"
    except BlockingIOError:
        # A non-blocking socket: wait for the reply first.
        assert select.select([stream], [], [], 10)[0], "no echo reply"
        return stream.recv(4) == b"ping"

def dns(name, record_type=1):
    query_id = random.randrange(65536)
    query = struct.pack(">HHHHHH", query_id, 0x0100, 1, 0, 0, 0)
    for label in name.split("."):
        query += bytes([len(label)]) + label.encode()
    query += b"\0" + struct.pack(">HH", record_type, 1)
    # Any server: the sandbox answers every address.
    udp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    udp.settimeout(5)
    udp.sendto(query, ("192.0.2.1", 53))
    response, server = udp.recvfrom(4096)
    assert server == ("192.0.2.1", 53), server
    assert struct.unpack(">H", response[:2])[0] == query_id
    code = response[3] & 0xf
    answers = struct.unpack(">H", response[6:8])[0]
    address = None
    if answers and record_type == 1:
        address = socket.inet_ntoa(response[-4:])
    elif answers and record_type == 28:
        address = socket.inet_ntop(socket.AF_INET6, response[-16:])
    return code, address

def main(command, *args):
    if command == "domain":
        name, port, expected = args
        code, address = dns(name)
        if code == 3:
            return expected == "deny"
        assert code == 0 and address is not None, (code, address)
        with socket.socket() as stream:
            try:
                stream.connect((address, int(port)))
            except PermissionError:
                return expected == "deny"
            return expected == "allow"
    if command == "tcp":
        host, port = args[0], int(args[1])
        expected = [getattr(errno, name) for name in args[2:]]
        # Blocking: the sandbox reports the host leg's exact failure to a
        # blocking connect, and the echo reply arrives in its own time.
        stream = socket.socket()
        try:
            stream.connect((host, port))
        except OSError as error:
            assert error.errno in expected, error
            return True
        assert not expected, "connect succeeded: expected " + ", ".join(args[2:])
        return echo(stream) and stream.getpeername()[1] == port
    if command == "tcp-nonblocking":
        host, port = args[0], int(args[1])
        if "reset" in args[2:]:
            # Succeed locally, then the host leg's refusal shows as a reset.
            stream = socket.socket()
            stream.setblocking(False)
            result = stream.connect_ex((host, port))
            assert result == 0, os.strerror(result)
            assert select.select([stream], [], [], 5)[0]
            try:
                stream.recv(1)
            except ConnectionResetError:
                return True
            return False
        expected = [getattr(errno, name) for name in args[2:]]
        stream = socket.socket()
        stream.setblocking(False)
        result = stream.connect_ex((host, port))
        if result != 0:
            assert result in expected, os.strerror(result)
            return True
        assert not expected, "connect succeeded: expected " + ", ".join(args[2:])
        return echo(stream)
    if command == "tcp-name":
        name, port = args[0], int(args[1])
        expected = [getattr(errno, name) for name in args[2:]]
        code, address = dns(name)
        assert code == 0, code
        stream = socket.socket()
        try:
            stream.connect((address, port))
        except OSError as error:
            assert error.errno in expected, error
            return True
        assert not expected, "connect succeeded: expected " + ", ".join(args[2:])
        return echo(stream)
    if command == "local-server":
        server = socket.create_server(("127.0.0.1", 0))
        client = socket.create_connection(server.getsockname(), timeout=5)
        connection, _ = server.accept()
        client.sendall(b"hi")
        return connection.recv(2) == b"hi"
    if command == "udp-send":
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as udp:
            udp.connect(("127.0.0.1", int(args[0])))
            assert udp.send(b"ping") == 4
            # Keep the relay alive until the host observes the denial.
            return sys.stdin.readline() == ""
    if command == "udp":
        host, port, mode = args[0], int(args[1]), args[2]
        udp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        udp.settimeout(3)
        if mode == "connect":
            udp.connect((host, port))
            udp.send(b"ping")
            return udp.recv(4) == b"ping"
        udp.sendto(b"ping", (host, port))
        data, source = udp.recvfrom(4)
        return data == b"ping" and source == (host, port)
    if command == "dns":
        name, verdict, record = args[0], args[1], int(args[2])
        code, address = dns(name, record)
        if verdict == "nxdomain":
            return code == 3
        return (
            code == 0
            and ipaddress.ip_address(address) in (FAKE_V6 if record == 28 else FAKE)
        )
    if command == "outward-address":
        # getifaddrs finds an IPv4 address outside loopback, as programs that
        # check whether they're online, such as Nix, require.
        import ctypes
        class Ifaddrs(ctypes.Structure):
            pass
        Ifaddrs._fields_ = [
            ("next", ctypes.POINTER(Ifaddrs)),
            ("name", ctypes.c_char_p),
            ("flags", ctypes.c_uint),
            ("address", ctypes.c_void_p),
        ]
        libc = ctypes.CDLL(None, use_errno=True)
        head = ctypes.POINTER(Ifaddrs)()
        assert libc.getifaddrs(ctypes.byref(head)) == 0, os.strerror(ctypes.get_errno())
        addresses = []
        entry = head
        while entry:
            address = entry.contents.address
            if address and ctypes.c_ushort.from_address(address).value == socket.AF_INET:
                # struct sockaddr_in: family, port, then the address.
                octets = bytes((ctypes.c_ubyte * 4).from_address(address + 4))
                addresses.append(ipaddress.ip_address(octets))
            entry = entry.contents.next
        libc.freeifaddrs(head)
        return any(not address.is_loopback for address in addresses)
    if command == "resolve":
        # getaddrinfo: the sandbox's DNS answers.
        return ipaddress.ip_address(socket.gethostbyname(args[0])) in FAKE
    if command == "ping-socket":
        expected = [getattr(errno, name) for name in args]
        try:
            socket.socket(socket.AF_INET, socket.SOCK_DGRAM, socket.IPPROTO_ICMP)
        except OSError as error:
            assert error.errno in expected, error
            return True
        raise AssertionError("ping socket allowed")
    if command == "unix-connect":
        path = args[0]
        expected = [getattr(errno, name) for name in args[1:]]
        stream = socket.socket(socket.AF_UNIX)
        stream.settimeout(5)
        try:
            stream.connect(path)
        except OSError as error:
            assert error.errno in expected, error
            return True
        assert not expected, "connect succeeded: expected " + ", ".join(args[1:])
        return echo(stream)
    if command == "unix-bind":
        path = args[0]
        expected = [getattr(errno, name) for name in args[1:]]
        try:
            socket.socket(socket.AF_UNIX).bind(path)
        except OSError as error:
            assert error.errno in expected, error
            return True
        assert not expected, "bind succeeded: expected " + ", ".join(args[1:])
        return True
    if command == "unix-server":
        # A path, or a name starting with @ for an abstract address.
        address = "\0" + args[0][1:] if args[0].startswith("@") else args[0]
        server = socket.socket(socket.AF_UNIX)
        server.bind(address)
        server.listen()
        client = socket.socket(socket.AF_UNIX)
        client.settimeout(5)
        client.connect(address)
        connection, _ = server.accept()
        client.sendall(b"hi")
        return connection.recv(2) == b"hi"
    if command == "socketpair":
        kind = getattr(socket, args[0])
        first, second = socket.socketpair(socket.AF_UNIX, kind)
        first.send(b"hi")
        return second.recv(2) == b"hi"
    if command == "datagram-unix":
        # Both creation paths must fail with EPERM.
        for operation in (
            lambda: socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM),
            lambda: socket.socketpair(socket.AF_UNIX, socket.SOCK_DGRAM),
        ):
            try:
                operation()
            except OSError as error:
                assert error.errno == errno.EPERM, error
            else:
                raise AssertionError("datagram unix socket allowed")
        return True
    raise ValueError(command)

if __name__ == "__main__":
    sys.exit(0 if main(*sys.argv[1:]) else 1)
