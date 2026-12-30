# Independent implementation of the format

These programs format, read, check and write small volumes. They were written
from the text of the specification alone, without reference to the engine, in
order to find points that the text left open.

They follow an earlier draft of the specification. Later changes are not
included, for example the value of `last_snapshot` in a new snapshot and the
field `stored_len` of attributes. The programs are a test of the text and must
not be used on real volumes.
