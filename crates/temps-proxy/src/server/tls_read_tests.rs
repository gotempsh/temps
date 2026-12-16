// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! How many reads of the socket a TLS record costs the server.

use super::*;
use pingora_openssl::pkey::PKey;
use pingora_openssl::ssl::{Ssl, SslContext, SslMethod, SslVerifyMode};
use pingora_openssl::x509::X509;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::AtomicUsize;

/// A socket that counts the reads made of it, as a connection without a read
/// buffer in front of OpenSSL sees them: each one is a `recv`.
#[derive(Debug)]
struct CountedReads {
    socket: UnixStream,
    reads: Arc<AtomicUsize>,
}

impl Read for CountedReads {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.socket.read(buffer)
    }
}

impl Write for CountedReads {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.socket.write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.socket.flush()
    }
}

const RECORDS: usize = 20;

/// The reads a server makes of its socket to receive `RECORDS` records, each
/// sent and answered before the next, with `configure` applied to its
/// context.
fn reads_for_records(configure: impl FnOnce(&mut SslContextBuilder)) -> usize {
    const RECORD_BYTES: usize = 1200;

    let certificate = rcgen::generate_simple_self_signed(vec!["app.example.com".into()]).unwrap();
    let mut server_context = SslContext::builder(SslMethod::tls_server()).unwrap();
    server_context
        .set_certificate(&X509::from_der(certificate.cert.der()).unwrap())
        .unwrap();
    server_context
        .set_private_key(
            &PKey::private_key_from_der(&certificate.signing_key.serialize_der()).unwrap(),
        )
        .unwrap();
    configure(&mut server_context);
    let server = Ssl::new(&server_context.build()).unwrap();

    let (server_io, client_io) = UnixStream::pair().unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let counted = CountedReads {
        socket: server_io,
        reads: reads.clone(),
    };
    let serve = std::thread::spawn(move || {
        let mut stream = server.accept(counted).unwrap();
        let after_handshake = reads.load(Ordering::Relaxed);
        // The client sends no record before this arrives, so none can be read
        // together with the end of the handshake and go uncounted.
        stream.write_all(b"go").unwrap();
        let mut request = [0_u8; RECORD_BYTES];
        for _ in 0..RECORDS {
            stream.read_exact(&mut request).unwrap();
            stream.write_all(b"ok").unwrap();
        }
        let for_records = reads.load(Ordering::Relaxed) - after_handshake;
        let _ = stream.shutdown();
        for_records
    });

    let mut client_context = SslContext::builder(SslMethod::tls_client()).unwrap();
    // The test certificate is self-signed; this only counts the server's reads.
    client_context.set_verify(SslVerifyMode::NONE);
    let mut stream = Ssl::new(&client_context.build())
        .unwrap()
        .connect(client_io)
        .unwrap();
    let mut answer = [0_u8; 2];
    stream.read_exact(&mut answer).unwrap();
    assert_eq!(&answer, b"go");
    for _ in 0..RECORDS {
        // One write is one record, and the answer is read before the next,
        // so the server never finds two records waiting.
        stream.write_all(&[7_u8; RECORD_BYTES]).unwrap();
        stream.read_exact(&mut answer).unwrap();
        assert_eq!(&answer, b"ok");
    }
    let reads = serve.join().unwrap();
    drop(stream);
    reads
}

/// TLS listeners have no read buffer of their own, so what OpenSSL asks the
/// socket for is what the kernel is asked for.
#[test]
fn a_tls_record_costs_one_read_of_the_socket() {
    assert_eq!(reads_for_records(read_records_in_one_recv), RECORDS);
}

/// What the setting replaces: without it OpenSSL reads the record header,
/// then the body.
#[test]
fn without_read_ahead_a_tls_record_costs_two_reads() {
    assert_eq!(reads_for_records(|_| {}), 2 * RECORDS);
}
