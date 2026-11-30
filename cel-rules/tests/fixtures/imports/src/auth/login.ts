import { gate } from "../edge/gate";
import { helper } from "../domain/helper";

export const login = gate && helper;
export const lazy = () => import("../edge/gate");
