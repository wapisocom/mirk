// A small ssh server for tests: enough of the protocol for the real ssh program to sign in and to run
// commands. It has no users of its own and no protection: only for tests, only on 127.0.0.1.
//
// Usage: node ssh_server.mjs <settings.json>. It prints its port. The settings are read again for
// each connection:
//   key: any text; another text is another host key
//   methods: what may sign in, any of "publickey", "password", "keyboard-interactive"
//   user, password, code: `code` is asked after the password with "keyboard-interactive"
//   home, shell, path: where commands run, and with what
//   log: a file that gets one line for each attempt to sign in
//   silent: accept the connection and say nothing
//   refuse_commands: answer every command like a computer without a shell
//   greeting: what the shell prints at its start, for printf
//   drop_after: close the connection after that many wrong passwords
//   most_tries: end the connection after that many attempts that failed, as sshd does
// Connections through it (ProxyJump) go to the port on 127.0.0.1, whatever the name.
import crypto from "node:crypto";
import { spawn } from "node:child_process";
import fs from "node:fs";
import net from "node:net";
import path from "node:path";

const settingsFile = process.argv[2];
const u32 = (n) => {
  const b = Buffer.alloc(4);
  b.writeUInt32BE(n >>> 0);
  return b;
};
const str = (s) => {
  const b = Buffer.isBuffer(s) ? s : Buffer.from(s);
  return Buffer.concat([u32(b.length), b]);
};
const mpint = (b) => {
  let at = 0;
  while (at < b.length && b[at] === 0) at += 1;
  const rest = b.subarray(at);
  return str(rest[0] & 0x80 ? Buffer.concat([Buffer.from([0]), rest]) : rest);
};
const sha256 = (...parts) => crypto.createHash("sha256").update(Buffer.concat(parts)).digest();
const byte = (n) => Buffer.from([n]);
const fromPkcs8 = (prefix, raw) =>
  crypto.createPrivateKey({ key: Buffer.concat([Buffer.from(prefix, "hex"), raw]), format: "der", type: "pkcs8" });
const rawPublic = (key) => Buffer.from(key.export({ format: "jwk" }).x, "base64url");
const publicFrom = (crv, raw) =>
  crypto.createPublicKey({ key: { kty: "OKP", crv, x: raw.toString("base64url") }, format: "jwk" });

class Reader {
  constructor(buffer) {
    this.buffer = buffer;
    this.at = 0;
  }
  byte() {
    return this.buffer[this.at++];
  }
  u32() {
    this.at += 4;
    return this.buffer.readUInt32BE(this.at - 4);
  }
  bytes() {
    const length = this.u32();
    this.at += length;
    return this.buffer.subarray(this.at - length, this.at);
  }
  text() {
    return this.bytes().toString();
  }
}

class Connection {
  constructor(socket) {
    this.socket = socket;
    this.settings = JSON.parse(fs.readFileSync(settingsFile, "utf8"));
    this.input = Buffer.alloc(0);
    this.seqIn = 0;
    this.seqOut = 0;
    this.wrong = 0;
    this.channels = new Map();
    this.hostKey = fromPkcs8("302e020100300506032b657004220420", sha256(Buffer.from(this.settings.key || "one")));
    socket.on("error", () => {});
    socket.on("close", () => this.channels.forEach((channel) => channel.child?.kill()));
    if (this.settings.silent) return;
    this.version = "SSH-2.0-MirkTest_1.0";
    socket.write(`${this.version}\r\n`);
    socket.on("data", (data) => {
      this.input = Buffer.concat([this.input, data]);
      try {
        this.read();
      } catch (error) {
        process.stderr.write(`${error.stack}\n`);
        socket.destroy();
      }
    });
  }

  log(line) {
    if (this.settings.log) fs.appendFileSync(this.settings.log, `${line}\n`);
  }

  read() {
    if (!this.theirVersion) {
      const end = this.input.indexOf("\n");
      if (end < 0) return;
      this.theirVersion = this.input.subarray(0, end).toString().replace(/\r$/, "");
      this.input = this.input.subarray(end + 1);
      this.sendKexInit();
    }
    for (let packet = this.nextPacket(); packet; packet = this.nextPacket()) this.handle(packet);
  }

  nextPacket() {
    const { decipher, macIn } = this;
    if (!decipher) {
      if (this.input.length < 4) return null;
      const length = this.input.readUInt32BE(0);
      if (this.input.length < 4 + length) return null;
      const packet = this.input.subarray(5, 4 + length - this.input[4]);
      this.input = this.input.subarray(4 + length);
      this.seqIn += 1;
      return packet;
    }
    if (!this.head) {
      if (this.input.length < 16) return null;
      this.head = decipher.update(this.input.subarray(0, 16));
      this.input = this.input.subarray(16);
    }
    const length = this.head.readUInt32BE(0);
    const rest = 4 + length - 16;
    if (this.input.length < rest + 32) return null;
    const plain = Buffer.concat([this.head, decipher.update(this.input.subarray(0, rest))]);
    const mac = crypto.createHmac("sha256", macIn).update(u32(this.seqIn)).update(plain).digest();
    if (!mac.equals(this.input.subarray(rest, rest + 32))) throw new Error("wrong mac");
    this.input = this.input.subarray(rest + 32);
    this.head = null;
    this.seqIn += 1;
    return plain.subarray(5, 4 + length - plain[4]);
  }

  send(...parts) {
    const payload = Buffer.concat(parts);
    const block = this.cipher ? 16 : 8;
    let padding = block - ((5 + payload.length) % block);
    if (padding < 4) padding += block;
    const packet = Buffer.concat([u32(1 + payload.length + padding), byte(padding), payload, crypto.randomBytes(padding)]);
    if (this.cipher) {
      const mac = crypto.createHmac("sha256", this.macOut).update(u32(this.seqOut)).update(packet).digest();
      this.socket.write(Buffer.concat([this.cipher.update(packet), mac]));
    } else {
      this.socket.write(packet);
    }
    this.seqOut += 1;
  }

  sendKexInit() {
    const cipher = "aes256-ctr";
    const mac = "hmac-sha2-256";
    const lists = ["curve25519-sha256,curve25519-sha256@libssh.org", "ssh-ed25519", cipher, cipher, mac, mac, "none", "none", "", ""];
    this.ourKexInit = Buffer.concat([byte(20), crypto.randomBytes(16), ...lists.map(str), byte(0), u32(0)]);
    this.send(this.ourKexInit);
  }

  exchangeKeys(theirs) {
    const own = crypto.generateKeyPairSync("x25519");
    const ownPublic = rawPublic(own.publicKey);
    const secret = mpint(crypto.diffieHellman({ privateKey: own.privateKey, publicKey: publicFrom("X25519", theirs) }));
    const hostKey = Buffer.concat([str("ssh-ed25519"), str(rawPublic(crypto.createPublicKey(this.hostKey)))]);
    const seen = [this.theirVersion, this.version, this.theirKexInit, this.ourKexInit, hostKey, theirs, ownPublic];
    const hash = sha256(...seen.map(str), secret);
    this.session ??= hash;
    const signature = Buffer.concat([str("ssh-ed25519"), str(crypto.sign(null, hash, this.hostKey))]);
    this.send(byte(31), str(hostKey), str(ownPublic), str(signature));
    this.send(byte(21));
    const derive = (letter) => sha256(secret, hash, Buffer.from(letter), this.session);
    this.cipher = crypto.createCipheriv("aes-256-ctr", derive("D"), derive("B").subarray(0, 16));
    this.macOut = derive("F");
    this.next = {
      decipher: crypto.createDecipheriv("aes-256-ctr", derive("C"), derive("A").subarray(0, 16)),
      macIn: derive("E"),
    };
  }

  handle(packet) {
    const reader = new Reader(packet);
    const type = reader.byte();
    if (type === 1) this.socket.end();
    else if (type === 20) this.theirKexInit = Buffer.from(packet);
    else if (type === 30) this.exchangeKeys(Buffer.from(reader.bytes()));
    else if (type === 21) Object.assign(this, this.next);
    else if (type === 5) this.send(byte(6), str(reader.bytes()));
    else if (type === 50) this.signIn(reader);
    else if (type === 61) this.answered(reader);
    else if (type >= 80) this.serve(type, reader);
  }

  refuse(isPassword = false) {
    if (isPassword) this.wrong += 1;
    this.failed = (this.failed || 0) + 1;
    if (this.failed >= this.settings.most_tries) {
      this.send(byte(1), u32(2), str("Too many authentication failures"), str(""));
      this.socket.end();
      return;
    }
    if (this.settings.drop_after && this.wrong >= this.settings.drop_after) {
      this.socket.destroy();
      return;
    }
    this.send(byte(51), str(this.settings.methods.join(",")), byte(0));
  }

  accept(how) {
    this.log(`in ${how}`);
    this.isIn = true;
    this.send(byte(52));
  }

  signIn(reader) {
    const { settings } = this;
    const user = reader.text();
    const service = reader.text();
    const method = reader.text();
    if (method === "none") {
      this.send(byte(51), str(settings.methods.join(",")), byte(0));
      return;
    }
    const may = settings.methods.includes(method) && user === settings.user;
    if (method === "password") {
      reader.byte();
      const right = may && reader.text() === settings.password;
      if (right) this.accept(method);
      else {
        this.log(`wrong ${method}`);
        this.refuse(true);
      }
    } else if (method === "keyboard-interactive" && settings.methods.includes(method)) {
      this.may = may;
      this.step = "Password: ";
      this.ask();
    } else if (method === "publickey") {
      const signed = reader.byte();
      const algorithm = reader.text();
      const key = Buffer.from(reader.bytes());
      if (!may || !this.isAllowed(key)) {
        this.log("wrong publickey");
        this.refuse();
      } else if (!signed) {
        this.send(byte(60), str(algorithm), str(key));
      } else {
        const text = [str(this.session), byte(50), str(user), str(service), str(method), byte(1), str(algorithm), str(key)];
        const signature = new Reader(reader.bytes());
        signature.text();
        const raw = new Reader(key);
        raw.text();
        const isRight = crypto.verify(null, Buffer.concat(text), publicFrom("Ed25519", raw.bytes()), signature.bytes());
        if (isRight) this.accept(method);
        else this.refuse();
      }
    } else {
      this.refuse();
    }
  }

  isAllowed(key) {
    try {
      const lines = fs.readFileSync(path.join(this.settings.home, ".ssh", "authorized_keys"), "utf8").split("\n");
      return lines.some((line) => / ?ssh-ed25519 /.test(` ${line}`) && line.split(" ").includes(key.toString("base64")));
    } catch {
      return false;
    }
  }

  ask() {
    this.send(byte(60), str(""), str(""), str(""), u32(1), str(this.step), byte(0));
  }

  answered(reader) {
    const { settings } = this;
    const answer = reader.u32() ? reader.text() : "";
    const right = this.may && answer === (this.step === "Password: " ? settings.password : settings.code);
    if (!right) {
      this.log(`wrong ${this.step.trim()}`);
      this.refuse(true);
    } else if (settings.code && this.step === "Password: ") {
      this.step = "Verification code: ";
      this.ask();
    } else {
      this.accept("keyboard-interactive");
    }
  }

  serve(type, reader) {
    if (!this.isIn) throw new Error("not signed in");
    if (type === 80) {
      reader.text();
      if (reader.byte()) this.send(byte(82));
      return;
    }
    if (type === 90) {
      const kind = reader.text();
      const theirs = reader.u32();
      const channel = { theirs, window: reader.u32(), most: reader.u32(), waiting: [], id: this.channels.size };
      this.channels.set(channel.id, channel);
      if (kind === "direct-tcpip") {
        reader.text();
        this.connect(channel, reader.u32());
        return;
      }
      this.send(byte(91), u32(theirs), u32(channel.id), u32(2 ** 30), u32(32768));
      return;
    }
    const channel = this.channels.get(reader.u32());
    if (!channel) return;
    if (type === 93) {
      channel.window += reader.u32();
      this.flush(channel);
    } else if (type === 94) {
      const data = Buffer.from(reader.bytes());
      if (channel.child?.stdin.writable) channel.child.stdin.write(data);
      this.send(byte(93), u32(channel.theirs), u32(data.length));
    } else if (type === 96) {
      channel.child?.stdin.end();
    } else if (type === 97) {
      channel.child?.kill();
    } else if (type === 98) {
      const what = reader.text();
      const wantsReply = reader.byte();
      if (what === "exec") {
        if (wantsReply) this.send(byte(99), u32(channel.theirs));
        this.run(channel, reader.text());
      } else if (wantsReply) {
        this.send(byte(100), u32(channel.theirs));
      }
    }
  }

  connect(channel, port) {
    const to = net.connect(port, "127.0.0.1", () => {
      this.send(byte(91), u32(channel.theirs), u32(channel.id), u32(2 ** 30), u32(32768));
    });
    channel.isTunnel = true;
    channel.child = { stdin: to, kill: () => to.destroy() };
    to.on("error", () => {});
    to.on("data", (data) => {
      channel.waiting.push([0, data]);
      this.flush(channel);
    });
    to.on("close", () => {
      channel.code = 0;
      this.flush(channel);
    });
  }

  run(channel, command) {
    const { settings } = this;
    if (settings.refuse_commands) {
      channel.waiting.push([1, Buffer.from("'exec' is not recognized as an internal or external command.\r\n")]);
      channel.code = 1;
      this.flush(channel);
      return;
    }
    const env = { ...process.env, HOME: settings.home, MSYS: "" };
    delete env.USERPROFILE;
    if (settings.path) {
      const name = Object.keys(env).find((key) => key.toUpperCase() === "PATH") || "PATH";
      env[name] = `${settings.path}${path.delimiter}${env[name] || ""}`;
    }
    const greeting = settings.greeting ? `printf '${settings.greeting}'; ` : "";
    const child = spawn(settings.shell, ["-c", greeting + command], { cwd: settings.home, env, windowsHide: true });
    channel.child = child;
    child.stdin.on("error", () => {});
    const pass = (kind) => (data) => {
      channel.waiting.push([kind, data]);
      this.flush(channel);
    };
    child.stdout.on("data", pass(0));
    child.stderr.on("data", pass(1));
    child.on("close", (code) => {
      channel.code = code ?? 1;
      this.flush(channel);
    });
  }

  flush(channel) {
    while (channel.waiting.length && channel.window > 0) {
      const [kind, data] = channel.waiting[0];
      const length = Math.min(data.length, channel.window, channel.most, 32000);
      const part = data.subarray(0, length);
      if (length === data.length) channel.waiting.shift();
      else channel.waiting[0][1] = data.subarray(length);
      channel.window -= length;
      if (kind) this.send(byte(95), u32(channel.theirs), u32(1), str(part));
      else this.send(byte(94), u32(channel.theirs), str(part));
    }
    if (channel.code !== undefined && !channel.waiting.length && !channel.isOver) {
      channel.isOver = true;
      if (!channel.isTunnel) this.send(byte(98), u32(channel.theirs), str("exit-status"), byte(0), u32(channel.code));
      this.send(byte(96), u32(channel.theirs));
      this.send(byte(97), u32(channel.theirs));
    }
  }
}

const server = net.createServer((socket) => new Connection(socket));
server.listen(0, "127.0.0.1", () => process.stdout.write(`${server.address().port}\n`));
// It ends with the test.
process.stdin.on("end", () => process.exit(0)).resume();
