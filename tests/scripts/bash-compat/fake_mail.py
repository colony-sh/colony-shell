#!/usr/bin/env python3
"""A mail server with one letter in its inbox. Writes its IMAP and SMTP ports to argv[1]."""
import socketserver
import sys
import threading

LETTER = (b"From: Bob <bob@example.com>\r\nTo: ann@example.com\r\nSubject: Lunch\r\n"
          b"Message-ID: <1@bob>\r\n\r\nxyzzy at noon\r\n")


class Imap(socketserver.StreamRequestHandler):
    def handle(self):
        say = lambda text: self.wfile.write(text if isinstance(text, bytes) else text.encode())
        say("* OK fake\r\n")
        inbox = False
        for line in self.rfile:
            tag, _, rest = line.decode().strip().partition(" ")
            if tag == "DONE":
                say(f"{idle} OK done\r\n")
                continue
            command = rest.removeprefix("UID ").split(" ")[0]
            if command == "LIST":
                say('* LIST () "/" "INBOX"\r\n')
            elif command == "CAPABILITY":
                say("* CAPABILITY IMAP4rev1 IDLE MOVE UIDPLUS\r\n")
            elif command == "SELECT":
                say("* 1 EXISTS\r\n* OK [UIDVALIDITY 1] ok\r\n")
            elif command == "FETCH":
                say(f"* 1 FETCH (UID 1 FLAGS () RFC822.SIZE {len(LETTER)}")
                if "BODY.PEEK[]" in rest:
                    say(f" BODY[] {{{len(LETTER)}}}\r\n".encode() + LETTER)
                say(")\r\n")
            elif command == "IDLE":
                idle = tag
                say("+ idling\r\n")
                continue
            say(f"{tag} OK done\r\n")


class Smtp(socketserver.StreamRequestHandler):
    def handle(self):
        self.wfile.write(b"220 fake\r\n")
        for line in self.rfile:
            hello = line.upper().startswith(b"EHLO")
            self.wfile.write(b"250-fake\r\n250 AUTH PLAIN\r\n" if hello else b"250 ok\r\n")


class Server(socketserver.ThreadingTCPServer):
    daemon_threads = True


imap, smtp = Server(("127.0.0.1", 0), Imap), Server(("127.0.0.1", 0), Smtp)
threading.Thread(target=imap.serve_forever, daemon=True).start()
with open(sys.argv[1], "w") as out:
    out.write(f"{imap.server_address[1]} {smtp.server_address[1]}\n")
smtp.serve_forever()
