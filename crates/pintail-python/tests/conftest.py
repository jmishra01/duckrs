import pytest

import pintail


@pytest.fixture
def con():
    connection = pintail.connect()
    yield connection
    connection.close()
