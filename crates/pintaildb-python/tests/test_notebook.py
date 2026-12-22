import json
import os
import signal
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
from urllib.parse import parse_qs, urlsplit

import pytest

import pintaildb


@pytest.fixture(autouse=True)
def own_folders(tmp_path, monkeypatch):
    """The notebooks of a test are in its own folder, and so is what the notebook keeps for the user."""
    monkeypatch.setenv("PINTAILDB_NOTEBOOK_DATA", str(tmp_path / "kept"))
    monkeypatch.chdir(tmp_path)


def request(notebook, path, body=None, token=None):
    url = urlsplit(notebook.url)
    token = token or parse_qs(url.query)["token"][0]
    data = None if body is None else json.dumps(body).encode()
    headers = {"Authorization": f"Bearer {token}", "Content-Type": "application/json"}
    made = urllib.request.Request(f"http://{url.netloc}{path}", data=data, headers=headers)
    with urllib.request.urlopen(made, timeout=30) as answer:
        return answer.read()


def info(notebook):
    return json.loads(request(notebook, "/api/info"))


def run(notebook, sql):
    return request(notebook, "/api/run", {"sql": sql})


def test_a_connections_notebook_shares_its_database(con):
    con.execute("CREATE TABLE t AS SELECT 42 AS i")
    with con.notebook(port=0, open_browser=False) as notebook:
        assert isinstance(notebook, pintaildb.Notebook)
        assert notebook.running
        assert notebook.url in repr(notebook)
        assert info(notebook)["database"] == ":memory:"
        run(notebook, "CREATE TABLE made AS SELECT i + 1 AS j FROM t")
        assert con.execute("SELECT j FROM made").fetchone() == (43,)
        # the notebook's folder is searched by the notebook only
        assert con.execute("SELECT current_setting('file_search_path')").fetchone() == ("",)
    assert not notebook.running
    assert "stopped" in repr(notebook)
    notebook.stop()
    # the connection goes on
    assert con.execute("SELECT count(*) FROM made").fetchone() == (1,)


def test_notebooks_of_a_file_that_is_open_share_its_database(tmp_path):
    path = str(tmp_path / "open.db")
    with pintaildb.connect(path) as con:
        con.execute("CREATE TABLE t AS SELECT 1 AS i")
        with (
            pintaildb.notebook(path, port=0, open_browser=False) as a,
            pintaildb.notebook(path, port=0, open_browser=False) as b,
        ):
            run(a, "INSERT INTO t VALUES (2)")
            run(b, "INSERT INTO t VALUES (3)")
            assert con.execute("SELECT sum(i) FROM t").fetchone() == (6,)
        con.execute("INSERT INTO t VALUES (4)")
    with pintaildb.connect(path) as con:
        assert con.execute("SELECT sum(i) FROM t").fetchone() == (10,)


def test_the_page_stops_the_notebook_and_the_program_goes_on(con):
    notebook = con.notebook(port=0, open_browser=False)
    assert info(notebook)["can_stop"] is True
    request(notebook, "/api/stop", {})
    notebook.wait()
    assert not notebook.running
    assert con.execute("SELECT 42").fetchone() == (42,)


@pytest.mark.parametrize("how", ["connection", "default", "given", "file"])
def test_no_stop_keeps_the_page_from_stopping_it(con, how):
    options = {"port": 0, "open_browser": False, "no_stop": True}
    if how == "connection":
        notebook = con.notebook(**options)
    elif how == "default":
        notebook = pintaildb.notebook(**options)
    elif how == "given":
        notebook = pintaildb.notebook(connection=con, **options)
    else:
        notebook = pintaildb.notebook("a.db", **options)
    with notebook:
        assert info(notebook)["can_stop"] is False
        with pytest.raises(urllib.error.HTTPError) as refused:
            request(notebook, "/api/stop", {})
        assert refused.value.code == 403
        assert notebook.running
    # the program still stops it
    assert not notebook.running


def test_stop_after_is_read_and_passed_on(con):
    options = {"port": 0, "open_browser": False}
    with con.notebook(**options) as notebook:
        assert info(notebook)["stop_after"] is None
    with con.notebook(stop_after="90m", **options) as notebook:
        assert info(notebook)["stop_after"] == "90 minutes"
    with pintaildb.notebook("a.db", stop_after="2h", **options) as notebook:
        assert info(notebook)["stop_after"] == "2 hours"
    for wrong in ["soon", "10s"]:
        with pytest.raises(pintaildb.InvalidInputException, match="stop_after"):
            con.notebook(stop_after=wrong, **options)


def test_listen_takes_an_address_of_this_computer(con):
    options = {"port": 0, "open_browser": False}
    with con.notebook(listen="0.0.0.0", **options) as notebook:
        link = urlsplit(notebook.url)
        assert link.hostname != "0.0.0.0"
        # at the loopback address, as a firewall may keep this computer from its others
        token = parse_qs(link.query)["token"][0]
        asked = urllib.request.Request(
            f"http://127.0.0.1:{link.port}/api/info", headers={"Authorization": f"Bearer {token}"}
        )
        with urllib.request.urlopen(asked, timeout=30) as answer:
            assert json.load(answer)["database"] == ":memory:"
    with pytest.raises(pintaildb.InvalidInputException, match="not an IP address"):
        con.notebook(listen="server.example", **options)
    with pytest.raises(pintaildb.Error, match="isn't an address of this computer"):
        pintaildb.notebook("a.db", listen="192.0.2.1", **options)


def test_the_page_is_served_and_the_api_needs_the_token(con):
    with con.notebook(port=0, open_browser=False) as notebook:
        with urllib.request.urlopen(notebook.url, timeout=30) as page:
            assert b"PintailDB Notebook" in page.read()
        with pytest.raises(urllib.error.HTTPError) as refused:
            request(notebook, "/api/info", token="wrong")
        assert refused.value.code == 401


def test_a_python_function_runs_in_a_cell(con):
    pytest.importorskip("pyarrow")

    def twice(i: int) -> int:
        return 2 * i

    con.create_function("twice", twice)
    with con.notebook(port=0, open_browser=False) as notebook:
        run(notebook, "CREATE TABLE made AS SELECT twice(21) AS i")
    assert con.execute("SELECT i FROM made").fetchone() == (42,)


def test_without_files_the_default_connection_is_used():
    pintaildb.execute("CREATE OR REPLACE TABLE of_default AS SELECT 1 AS i")
    with pintaildb.notebook(port=0, open_browser=False) as notebook:
        run(notebook, "INSERT INTO of_default VALUES (2)")
    assert pintaildb.execute("SELECT sum(i) FROM of_default").fetchone() == (3,)
    pintaildb.execute("DROP TABLE of_default")


def test_a_database_file_is_let_go_of_when_the_notebook_stops(tmp_path):
    (tmp_path / "data").mkdir()
    file = tmp_path / "data" / "sales.db"
    with pintaildb.notebook(file, port=0, open_browser=False) as notebook:
        assert info(notebook)["database"] == str(file)
        assert os.path.samefile(info(notebook)["notebook_dir"], file.parent)
        run(notebook, "CREATE TABLE t AS SELECT 7 AS i")
    # another process could not open the file while this one has it
    code = "import sys, pintaildb; print(pintaildb.connect(sys.argv[1]).execute('FROM t').fetchone())"
    other = subprocess.run([sys.executable, "-c", code, str(file)], capture_output=True, text=True, timeout=60)
    assert other.stdout.strip() == "(7,)", other.stderr
    with pintaildb.notebook(file, port=0, open_browser=False, read_only=True) as notebook:
        assert info(notebook)["read_only"] is True


def test_a_notebook_on_a_connection_runs_on_its_database(con, tmp_path):
    saved = {"format": "pintaildb-notebook/1", "database": "gone.db", "cells": []}
    (tmp_path / "q.pnb").write_text(json.dumps(saved))
    with con.notebook("q.pnb", port=0, open_browser=False) as notebook:
        assert info(notebook)["notebook"] == "q.pnb"
        assert info(notebook)["database"] == ":memory:"
    # on its own it opens the database it was saved with
    with pytest.raises(pintaildb.InvalidInputException, match="isn't there"):
        pintaildb.notebook("q.pnb", port=0, open_browser=False)


def test_a_port_in_use_gives_a_free_one(con):
    with con.notebook(port=0, open_browser=False) as first:
        port = urlsplit(first.url).port
        with con.notebook(port=port, open_browser=False) as second:
            assert urlsplit(second.url).port != port
            assert info(second)["database"] == ":memory:"


def test_wrong_arguments(con):
    with pytest.raises(pintaildb.InvalidInputException, match="not a notebook"):
        con.notebook("sales.db", open_browser=False)
    with pytest.raises(pintaildb.InvalidInputException, match="at most one database"):
        pintaildb.notebook("a.db", "b.db", open_browser=False)
    with pytest.raises(pintaildb.InvalidInputException, match="read_only"):
        pintaildb.notebook(connection=con, read_only=True, open_browser=False)
    with pytest.raises(pintaildb.InvalidInputException, match="at most one file"):
        pintaildb.notebook("a.db", "q.pnb", connection=con, open_browser=False)
    con.close()
    with pytest.raises(pintaildb.ConnectionException):
        con.notebook(open_browser=False)


def test_stop_ends_running_and_waiting_queries(con):
    notebook = con.notebook(port=0, open_browser=False)
    answers = []

    def slow():
        try:
            sql = "SELECT count(*) FROM range(100000000) a, range(100000) b WHERE a.range % 7 = b.range % 5"
            answers.append(run(notebook, sql))
        except urllib.error.HTTPError as e:
            answers.append(e.read())

    threads = [threading.Thread(target=slow) for _ in range(3)]
    for thread in threads:
        thread.start()
    time.sleep(0.5)
    started = time.monotonic()
    notebook.stop()
    assert time.monotonic() - started < 4
    for thread in threads:
        thread.join(10)
    # one query was running, the others waited for their turn
    assert sorted(b"Interrupted" in answer for answer in answers) == [False, False, True], answers
    assert sum(b"stopped" in answer for answer in answers) == 2, answers
    assert con.execute("SELECT 1").fetchone() == (1,)


def test_wait_returns_when_another_thread_stops_the_notebook(con):
    notebook = con.notebook(port=0, open_browser=False)
    threading.Timer(0.2, notebook.stop).start()
    notebook.wait()
    assert not notebook.running


def test_the_end_of_the_program_stops_the_notebook(tmp_path):
    code = (
        "import pintaildb\n"
        "con = pintaildb.connect('a.db')\n"
        "con.notebook(port=0, open_browser=False)\n"
        "con.execute('CREATE TABLE t AS SELECT 1 AS i')\n"
    )
    subprocess.run([sys.executable, "-c", code], check=True, timeout=60)
    assert pintaildb.connect("a.db").execute("FROM t").fetchone() == (1,)


@pytest.mark.skipif(sys.platform == "win32", reason="sends SIGINT")
@pytest.mark.parametrize("command", ["wait", "module"])
def test_ctrl_c_stops_a_script_and_the_command(command):
    if command == "wait":
        code = (
            "import pintaildb\n"
            "notebook = pintaildb.notebook('a.db', port=0, open_browser=False)\n"
            "print(notebook.url, flush=True)\n"
            "notebook.wait()\n"
            "print('after', flush=True)\n"
        )
        args = [sys.executable, "-c", code]
    else:
        args = [sys.executable, "-m", "pintaildb", "notebook", "a.db", "--port", "0", "--no-browser"]
    process = subprocess.Popen(args, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    try:
        for line in process.stdout:
            if "token=" in line:
                break
        time.sleep(0.3)
        process.send_signal(signal.SIGINT)
        out, err = process.communicate(timeout=30)
    finally:
        process.kill()
    assert process.returncode == 0, err
    assert "Traceback" not in err
    if command == "wait":
        assert "after" in out


def test_the_command_runs_a_notebook_here(tmp_path):
    cells = [{"id": "a", "kind": "sql", "source": "SELECT 40 + 2 AS answer"}]
    (tmp_path / "q.pnb").write_text(json.dumps({"format": "pintaildb-notebook/1", "cells": cells}))
    command = [sys.executable, "-m", "pintaildb", "notebook", "q.pnb", "--run", "--report", "q.md"]
    ran = subprocess.run(command, capture_output=True, text=True, timeout=60)
    assert ran.returncode == 0, ran.stderr
    assert "42" in (tmp_path / "q.md").read_text(encoding="utf-8")


def test_the_module_without_a_command_says_how_to_use_it():
    ran = subprocess.run([sys.executable, "-m", "pintaildb"], capture_output=True, text=True, timeout=60)
    assert ran.returncode == 2
    assert "python -m pintaildb notebook" in ran.stderr
