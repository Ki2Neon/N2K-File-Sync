use super::*;
use std::{
    io::{BufWriter, Cursor},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

struct Mock {
    data: Cursor<Vec<u8>>,
    fail: bool,
    stopped: Arc<AtomicBool>,
}
impl Mock {
    fn new(data: Vec<u8>) -> Self {
        Self {
            data: Cursor::new(data),
            fail: false,
            stopped: Arc::default(),
        }
    }
}
impl Read for Mock {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.data.read(buf)
    }
}
impl Write for Mock {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.fail {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        self.data.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Lane for Mock {
    fn aborter(&self) -> Result<Box<dyn Fn() + Send + Sync>> {
        let stopped = self.stopped.clone();
        Ok(Box::new(move || stopped.store(true, Ordering::Release)))
    }
    fn finish(&mut self) -> Result<()> {
        Ok(())
    }
}

#[test]
fn primary_disconnect_is_terminal_even_on_buffered_drop() -> Result<()> {
    let mut main = Mock::new(vec![]);
    main.fail = true;
    let other = Mock::new(vec![]);
    let stopped = other.stopped.clone();
    let mut stripe = Stripe::new(main, vec![Box::new(other)])?;
    let mut io = BufWriter::with_capacity(65536, &mut stripe);
    io.write_all(&vec![0; 40000])?;
    assert!(io.flush().is_err());
    drop(io);
    assert!(stopped.load(Ordering::Acquire));
    assert!(stripe.write_all(&[7]).is_err());
    drop(stripe);
    Ok(())
}

#[test]
fn rejects_wrong_sequence_replays_truncation_and_bad_sizes() -> Result<()> {
    for (seq, n) in [(0, 0), (1, 2), (0, BLOCK + 1), (0, 1)] {
        let mut frame = &header(seq, n)[..];
        assert!(read_header(&mut frame, if n == 1 { 1 } else { 0 }).is_err());
    }
    for (seq, n) in [(0, 20000), (2, 20000), (1, 19999), (1, 20000)] {
        let mut main = header(0, 40000).to_vec();
        main.extend(vec![0; 20000]);
        let mut stripe = Stripe::new(
            Mock::new(main),
            vec![Box::new(Mock::new(header(seq, n).to_vec()))],
        )?;
        assert!(stripe.read_exact(&mut [0; 1]).is_err());
    }
    Ok(())
}

#[test]
fn lane_chunks_restore_order_across_tiny_reads() -> Result<()> {
    let mut main = header(0, 40001).to_vec();
    main.extend(vec![1; 20001]);
    main.extend(header(2, 1));
    main.push(3);
    let mut extra = header(1, 20000).to_vec();
    extra.extend(vec![2; 20000]);
    let mut stripe = Stripe::new(Mock::new(main), vec![Box::new(Mock::new(extra))])?;
    let mut data = vec![0; 40002];
    for part in data.chunks_mut(97) {
        stripe.read_exact(part)?;
    }
    assert!(data[..20001].iter().all(|n| *n == 1));
    assert!(data[20001..40001].iter().all(|n| *n == 2));
    assert_eq!(data[40001], 3);
    stripe.finish()
}
