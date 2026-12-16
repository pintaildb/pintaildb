"""Stopping running queries: Ctrl-C (a SIGINT handled on the main thread) and Connection.interrupt()."""

import _thread
import threading
import time

import pytest

import pintaildb

LONG_QUERY = "SELECT sum(i) FROM range(50000000000) t(i)"


def test_ctrl_c_stops_query(con):
    timer = threading.Timer(0.3, _thread.interrupt_main)
    timer.start()
    started = time.monotonic()
    with pytest.raises(KeyboardInterrupt):
        con.execute(LONG_QUERY)
    # 0.3 s until the signal; then within the 50 ms poll and the engine's next check
    assert time.monotonic() - started < 0.3 + 1.0
    timer.join()


def test_connection_usable_after_ctrl_c(con):
    timer = threading.Timer(0.2, _thread.interrupt_main)
    timer.start()
    with pytest.raises(KeyboardInterrupt):
        con.execute(LONG_QUERY)
    timer.join()
    # the interrupt does not stop the next query
    assert con.execute("SELECT count(*) FROM range(100000)").fetchone() == (100000,)


def test_ctrl_c_stops_relation(con):
    rel = con.sql(LONG_QUERY)
    timer = threading.Timer(0.2, _thread.interrupt_main)
    timer.start()
    with pytest.raises(KeyboardInterrupt):
        rel.fetchall()
    timer.join()


def test_interrupt_from_another_thread(con):
    timer = threading.Timer(0.3, con.interrupt)
    timer.start()
    started = time.monotonic()
    with pytest.raises(pintaildb.InterruptException):
        con.execute(LONG_QUERY)
    assert time.monotonic() - started < 0.3 + 1.0
    timer.join()
    assert con.execute("SELECT 1").fetchone() == (1,)


def test_other_threads_run_during_query(con):
    ticks = []
    stop = threading.Event()

    def tick():
        while not stop.is_set():
            ticks.append(1)
            time.sleep(0.01)

    thread = threading.Thread(target=tick)
    thread.start()
    timer = threading.Timer(0.5, con.interrupt)
    timer.start()
    with pytest.raises(pintaildb.InterruptException):
        con.execute(LONG_QUERY)
    stop.set()
    thread.join()
    timer.join()
    # the query held no GIL: the ticker ran all along. About 50 ticks in 0.5 s; slow CI runners oversleep, and a
    # query that held the GIL would let through one or two.
    assert len(ticks) > 5
