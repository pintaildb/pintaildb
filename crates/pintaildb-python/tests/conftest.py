import pytest

import pintaildb


@pytest.fixture
def con():
    connection = pintaildb.connect()
    yield connection
    connection.close()
