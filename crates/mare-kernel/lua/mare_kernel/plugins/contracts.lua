-- Host plugin `contracts` (batch-10 CK-2, ck2-interface.md §10): `mare.contracts`, the public reads of
-- the service contracts (were ctx:permitted / ctx:validate). A service is admitted under its contract
-- by mare.Service (mare_kernel/service.lua); nothing provides a plain table any more (CK-3 step 8).
local cordis = require("cordis")

local ContractsService = cordis.class("ContractsService", cordis.Service)

function ContractsService:constructor(ctx, config)
	cordis.Service.constructor(self, ctx, "contracts")
	local contracts = config.prims.contracts
	mare.contracts = { permitted = contracts.permitted, validate = contracts.validate }
end

return ContractsService
