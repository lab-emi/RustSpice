# SPDX-License-Identifier: Apache-2.0
# SPDX-FileCopyrightText: 2026 RustEDA contributors
"""Check the installed Python bridge with a resistive divider and its analytic derivatives."""
import numpy as np
from rustspice_py import PySimulator

sim = PySimulator("""Divider
V1 in 0 DC 3
R1 in out 1000
R2 out 0 2000
.op
.end
""")
dc = np.from_dlpack(sim.solve_dc_dlpack())
v, gradient = sim.solve_dc_adjoint_dlpack("out", [("R1", "r"), ("R2", "r")])
np.testing.assert_allclose(v, 2.0)
np.testing.assert_allclose(np.from_dlpack(gradient), [-2 / 3000, 1 / 3000])
sim.set_parameter("R2", "r", 1000.0)
np.testing.assert_allclose(np.from_dlpack(sim.solve_dc_dlpack()), [3, 1.5, -0.0015])
# The consumer retains the first solution after the wrapper goes out of scope.
np.testing.assert_allclose(dc, [3, 2, -0.001])
